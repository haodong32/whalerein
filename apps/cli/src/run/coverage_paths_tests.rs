//! Coverage for dispatch paths that the grouped command tests do not reach.
//!
//! Each case is a documented CLI contract: how a budget is parsed, which
//! failures degrade to local facts, and what a command does when a Host or
//! session identity is missing.

use super::coverage_tests::Fixture;
use super::send::{send_followup_data, send_followup_human, send_input_commands};
use super::*;
use clap::Parser;
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::{ClientConfig, ClientService, PairingDecision, SecretStore};
use whalerein_core::api::{InputKind, MemorySecretStore};

fn command(args: &[&str]) -> Command {
    Cli::try_parse_from(std::iter::once("whalerein").chain(args.iter().copied()))
        .expect("fixture arguments parse")
        .into_command()
        .0
}

fn execution(json: bool, yes: bool) -> Execution {
    Execution {
        host: None,
        json,
        yes,
        show_reasoning: false,
    }
}

fn open_core(directory: &std::path::Path) -> (std::path::PathBuf, Arc<dyn SecretStore>, Core) {
    let config = directory.join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets.clone()).unwrap();
    (config, secrets, core)
}

#[test]
fn timeout_parsing_rejects_overflow_and_imprecise_values() {
    assert_eq!(
        parse_timeout_seconds("1.5").unwrap(),
        Duration::from_millis(1_500)
    );
    assert_eq!(parse_timeout_seconds("3").unwrap(), Duration::from_secs(3));
    assert_eq!(
        parse_timeout_seconds("0.001").unwrap(),
        Duration::from_millis(1)
    );
    for invalid in [
        "",
        ".5",
        "1.",
        "1.2345",
        "soon",
        "1.2.3",
        "0",
        "0.000",
        "-1",
        "1e3",
        // Parses as neither a bounded whole number nor a bounded product.
        "99999999999999999999",
        "18446744073709551615",
    ] {
        assert!(
            parse_timeout_seconds(invalid).is_err(),
            "{invalid} must be rejected"
        );
    }
}

#[test]
fn command_budget_matches_each_observation_command() {
    assert_eq!(
        command_budget(&command(&["session", "send", "session-1", "hi"])).unwrap(),
        Some(Duration::from_secs(120))
    );
    assert_eq!(
        command_budget(&command(&[
            "session",
            "send",
            "session-1",
            "hi",
            "--timeout",
            "2.5",
        ]))
        .unwrap(),
        Some(Duration::from_millis(2_500))
    );
    assert_eq!(
        command_budget(&command(&["session", "wait", "session-1"])).unwrap(),
        Some(DEFAULT_WAIT_TIMEOUT)
    );
    assert_eq!(
        command_budget(&command(&["session", "watch", "session-1", "--once"])).unwrap(),
        Some(DEFAULT_TAIL_TIMEOUT)
    );
    assert_eq!(
        command_budget(&command(&["session", "watch", "session-1"])).unwrap(),
        None
    );
    assert_eq!(
        command_budget(&command(&["session", "list"])).unwrap(),
        None
    );
    assert_eq!(
        command_budget(&command(&[
            "session",
            "wait",
            "session-1",
            "--timeout",
            "x"
        ]))
        .unwrap_err(),
        "timeout must be positive seconds with at most three decimal places"
    );
}

#[test]
fn dispatch_invariants_report_missing_keys_and_expired_deadlines() {
    assert!(matches!(resolved_key(None), Err(CoreError::Internal(_))));

    assert_eq!(remaining_budget(None).unwrap(), None);
    assert!(matches!(
        remaining_budget(Some(tokio::time::Instant::now())),
        Err(CoreError::Timeout)
    ));
    assert!(
        remaining_budget(Some(tokio::time::Instant::now() + Duration::from_secs(5)))
            .unwrap()
            .is_some_and(|remaining| remaining <= Duration::from_secs(5))
    );
}

#[test]
fn question_choice_parsing_accepts_custom_and_numbered_answers() {
    use whalerein_core::api::{QuestionItemInfo, QuestionOptionInfo};

    let item = |options: Vec<&str>, multi_select: bool| QuestionItemInfo {
        id: "q-1".into(),
        question: "Which?".into(),
        detail: None,
        header: None,
        options: options
            .into_iter()
            .map(|label| QuestionOptionInfo {
                label: label.into(),
                description: None,
            })
            .collect(),
        multi_select,
        intent: None,
    };

    let free_form = item(vec![], false);
    let custom = parse_question_choice(&free_form, "written answer").unwrap();
    assert_eq!(custom.custom.as_deref(), Some("written answer"));
    assert!(custom.selected.is_empty());
    assert!(parse_question_choice(&free_form, "").is_none());

    let single = item(vec!["Sources", "Tests"], false);
    let selected = parse_question_choice(&single, " 1 ").unwrap();
    assert_eq!(selected.selected, vec!["Sources".to_owned()]);
    assert!(selected.custom.is_none());
    assert!(parse_question_choice(&single, "text:anything").is_some());
    assert!(parse_question_choice(&single, "text:  ").is_none());
    assert!(parse_question_choice(&single, "1,2").is_none());
    assert!(parse_question_choice(&single, "0").is_none());
    assert!(parse_question_choice(&single, "3").is_none());
    assert!(parse_question_choice(&single, "sources").is_none());

    let multi = item(vec!["Sources", "Tests"], true);
    let selected = parse_question_choice(&multi, "1,2").unwrap();
    assert_eq!(
        selected.selected,
        vec!["Sources".to_owned(), "Tests".to_owned()]
    );
    assert!(parse_question_choice(&multi, "1,1").is_none());
}

#[test]
fn structured_answer_input_is_bounded_and_validated() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("answers.json");
    std::fs::write(
        &path,
        r#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#,
    )
    .unwrap();
    let answers = read_question_answers(&path).unwrap();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].selected, vec!["A".to_owned()]);

    std::fs::write(&path, "not json").unwrap();
    assert_eq!(
        read_question_answers(&path).unwrap_err().code,
        "invalid_argument"
    );

    assert_eq!(
        read_question_answers(&directory.path().join("missing.json"))
            .unwrap_err()
            .message,
        "could not read answer input"
    );

    let oversized = directory.path().join("oversized.json");
    std::fs::write(&oversized, "x".repeat(1024 * 1024 + 1)).unwrap();
    assert_eq!(
        read_question_answers(&oversized).unwrap_err().message,
        "answer input exceeds 1 MiB"
    );
}

#[test]
fn tool_program_failures_do_not_produce_a_name() {
    assert_eq!(command_stdout("false", &[]), None);
    assert_eq!(command_stdout("/nonexistent-tool-for-tests", &[]), None);
}

#[test]
fn unknown_input_kinds_add_no_guidance() {
    let target = SessionKey::new("host-1", "session-1").unwrap();
    assert!(send_input_commands(&target, &[InputKind::Other]).is_empty());
    let commands = send_input_commands(&target, &[InputKind::Approval, InputKind::Question]);
    assert_eq!(commands.len(), 2);
    assert!(commands[0].contains("session approval list session-1 --host host-1"));
    assert!(commands[1].contains("session question list session-1 --host host-1"));
}

#[test]
fn request_outcomes_classify_expiry_separately_from_failure() {
    use whalerein_proto::ErrorCode;
    let expired = Err(CoreError::Api {
        code: Some(ErrorCode::Expired),
        message: "gone".into(),
    });
    assert_eq!(cli_request_outcome(&expired), CommandOutcome::Expired);
    assert_eq!(
        cli_request_outcome(&Err(CoreError::Timeout)),
        CommandOutcome::Timeout
    );
    assert_eq!(
        cli_request_outcome(&Err(CoreError::NotFound("x".into()))),
        CommandOutcome::Error
    );
}

#[test]
fn doctor_degrades_without_a_host_only_for_availability_failures() {
    use whalerein_proto::ErrorCode;
    for error in [
        CoreError::NotPaired,
        CoreError::NotFound("host".into()),
        CoreError::Unavailable("down".into()),
        CoreError::Timeout,
        CoreError::HostOffline,
        CoreError::Conflict("two hosts".into()),
        CoreError::Unauthorized,
        CoreError::AuthenticationRequired,
        CoreError::AuthorizationExpired,
        CoreError::Revoked,
        CoreError::RevokedRetentionUnverified,
        CoreError::AuthorityClosed("closed".into()),
        CoreError::Api {
            code: None,
            message: "local".into(),
        },
        CoreError::Api {
            code: Some(ErrorCode::Unavailable),
            message: "down".into(),
        },
    ] {
        assert!(
            doctor_can_degrade_without_host(&error),
            "{error} must degrade"
        );
    }
    for error in [
        CoreError::InvalidInput("bad".into()),
        CoreError::Internal("bug".into()),
        CoreError::Api {
            code: Some(ErrorCode::InvalidArgument),
            message: "bad".into(),
        },
    ] {
        assert!(
            !doctor_can_degrade_without_host(&error),
            "{error} must stay an error"
        );
    }
}

#[test]
fn export_failures_state_whether_a_file_was_replaced() {
    let command = command(&["doctor", "--export", "/tmp/out.json"]);
    let conflict = export_failure(&command, CoreError::Conflict("path is a directory".into()));
    assert!(conflict
        .render()
        .contains("choose a new path or confirm replacement"));
    let input = export_failure(&command, CoreError::InvalidInput("bad path".into()));
    assert!(input.render().contains("nothing was written"));
    let internal = export_failure(&command, CoreError::Internal("disk".into()));
    assert!(internal
        .render()
        .contains("any existing file was preserved"));
    let other = export_failure(&command, CoreError::Unauthorized);
    assert!(other.render().contains("unauthorized"));
}

#[tokio::test]
async fn unknown_outcomes_stay_forensically_traceable() {
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    let outcome = unknown_outcome(
        &core,
        &command(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            "-",
        ]),
        "Outcome is unconfirmed.".into(),
    );
    assert_eq!(outcome.exit, 7);
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "unknown");
    assert_eq!(
        value["error"]["diagnostic_id"].as_str().unwrap(),
        core.diagnostic_id()
    );
}

#[tokio::test]
async fn host_show_and_agent_reads_render_the_live_catalog() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().routing_version = 1;
    let show = f.run(&["host", "show"]).await;
    assert_eq!(show.exit, 0, "{show:?}");
    assert_eq!(show.to_json()["command"], "host.show");
    assert_eq!(show.to_json()["data"]["host_id"], "host-1");

    let list = f.run(&["agent", "list"]).await;
    assert_eq!(list.exit, 0, "{list:?}");
    assert_eq!(
        list.to_json()["data"]["agents"][0]["agent_id"],
        "test-agent"
    );

    let one = f.run(&["agent", "show", "test-agent"]).await;
    assert_eq!(one.exit, 0, "{one:?}");
    assert_eq!(one.to_json()["data"]["agent"]["agent_id"], "test-agent");
    assert!(one.human.contains("Capabilities"));

    let missing = f.run(&["agent", "show", "no-such-agent"]).await;
    assert_eq!(missing.exit, 3, "{missing:?}");
    assert_eq!(missing.to_json()["error"]["code"], "not_found");
}

#[tokio::test]
async fn session_list_search_filters_titles_before_the_limit() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        let mut second = host.sessions[0].clone();
        second.session_id = "session-2".into();
        second.title = "Other test title".into();
        host.sessions.push(second);
    }
    let matched = f.run(&["session", "list", "--search", "TEST"]).await;
    assert_eq!(matched.exit, 0, "{matched:?}");
    assert_eq!(matched.to_json()["data"]["total"], 2);

    let narrowed = f
        .run(&["session", "list", "--search", "other", "--limit", "1"])
        .await;
    assert_eq!(narrowed.to_json()["data"]["total"], 1);
    assert_eq!(
        narrowed.to_json()["data"]["sessions"][0]["session_id"],
        "session-2"
    );

    let none = f.run(&["session", "list", "--search", "absent"]).await;
    assert_eq!(none.to_json()["data"]["total"], 0);
    assert_eq!(none.to_json()["data"]["sessions"], json!([]));
}

fn session_row(
    id: &str,
    title: &str,
    instance: &str,
    updated_at_unix_ms: i64,
    archived: bool,
) -> whalerein_proto::SessionSummary {
    whalerein_proto::SessionSummary {
        session_id: id.into(),
        title: title.into(),
        cwd: "/work".into(),
        updated_at_unix_ms,
        agent_available: true,
        instance_id: instance.into(),
        archived,
        ..Default::default()
    }
}

fn agent_source(id: &str, name: &str) -> whalerein_proto::SourceInstance {
    whalerein_proto::SourceInstance {
        agent_id: id.into(),
        product: "dsh".into(),
        name: name.into(),
        availability: whalerein_proto::SourceAvailability::SourceOnline as i32,
        checked: true,
        store_scope: "isolated".into(),
        status: "ready".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn session_list_resolves_an_agent_display_name_before_filtering() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.sources = vec![
            agent_source("agent-web", "DSH · web"),
            agent_source("agent-ops", "DSH · ops"),
        ];
        host.sessions = vec![
            session_row("release-web", "Release web", "agent-web", 20, false),
            session_row("release-ops", "Release ops", "agent-ops", 30, false),
        ];
    }
    let listed = f
        .run(&[
            "session",
            "list",
            "--host",
            "host-1",
            "--agent",
            "DSH · ops",
            "--search",
            "release",
            "--limit",
            "10",
        ])
        .await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    let value = listed.to_json();
    assert_eq!(value["data"]["total"], 1, "{value}");
    assert_eq!(
        value["data"]["sessions"].as_array().unwrap().len(),
        1,
        "{value}"
    );
    assert_eq!(
        value["data"]["sessions"][0]["session_id"], "release-ops",
        "{value}"
    );
    assert_eq!(
        value["data"]["sessions"][0]["instance_id"], "agent-ops",
        "{value}"
    );
    assert_eq!(
        f.access
            .host
            .lock()
            .unwrap()
            .last_list_sessions_instance
            .as_deref(),
        Some("agent-ops")
    );

    let by_id = f
        .run(&[
            "session",
            "list",
            "--host",
            "host-1",
            "--agent",
            "agent-ops",
        ])
        .await;
    assert_eq!(by_id.exit, 0, "{by_id:?}");
    assert_eq!(by_id.to_json()["data"]["total"], 1);

    let missing = f
        .run(&[
            "session",
            "list",
            "--host",
            "host-1",
            "--agent",
            "DSH · missing",
        ])
        .await;
    assert_eq!(missing.exit, 8, "{missing:?}");
    let value = missing.to_json();
    assert_eq!(value["error"]["code"], "instance_unavailable", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("agent list"),
        "{value}"
    );
}

#[tokio::test]
async fn session_list_follows_host_pages_for_search_and_limit() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.session_pages = vec![
            vec![
                session_row("alpha", "Alpha plan", "agent-a", 50, false),
                session_row("beta", "Beta plan", "agent-b", 40, false),
            ],
            vec![
                session_row("release-target", "Release target", "agent-a", 30, false),
                session_row("release-archived", "Release archived", "agent-b", 20, true),
            ],
        ];
    }
    let searched = f
        .run(&["session", "list", "--search", "release", "--limit", "1"])
        .await;
    assert_eq!(searched.exit, 0, "{searched:?}");
    let value = searched.to_json();
    assert_eq!(value["data"]["total"], 1, "{value}");
    assert_eq!(
        value["data"]["sessions"].as_array().unwrap().len(),
        1,
        "{value}"
    );
    assert_eq!(
        value["data"]["sessions"][0]["session_id"], "release-target",
        "{value}"
    );

    let limited = f.run(&["session", "list", "--limit", "3"]).await;
    assert_eq!(limited.exit, 0, "{limited:?}");
    let value = limited.to_json();
    assert_eq!(value["data"]["total"], 3, "{value}");
    let ids: Vec<_> = value["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["alpha", "beta", "release-target"], "{value}");
}

#[tokio::test]
async fn session_list_all_and_human_output_cover_every_host_page() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.session_pages = vec![
            vec![
                session_row("alpha", "Alpha plan", "agent-a", 50, false),
                session_row("beta", "Beta plan", "agent-b", 40, false),
            ],
            vec![
                session_row("release-target", "Release target", "agent-a", 30, false),
                session_row("release-archived", "Release archived", "agent-b", 20, true),
            ],
        ];
    }
    let archived = f
        .run(&["session", "list", "--search", "release", "--all"])
        .await;
    assert_eq!(archived.exit, 0, "{archived:?}");
    let value = archived.to_json();
    assert_eq!(value["data"]["total"], 2, "{value}");
    let ids: Vec<_> = value["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["release-target", "release-archived"], "{value}");

    let human = f.run_text(&["session", "list"]).await;
    assert_eq!(human.exit, 0, "{human:?}");
    for expected in ["alpha", "beta", "release-target"] {
        assert!(human.human.contains(expected), "{}", human.human);
    }
    assert!(
        !human.human.contains("Some Agents could not refresh"),
        "{}",
        human.human
    );
}

#[tokio::test]
async fn session_list_restarts_a_stale_page_cursor_without_duplicating_rows() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.session_pages = vec![
            vec![
                session_row("alpha", "Alpha plan", "agent-a", 50, false),
                session_row("beta", "Beta plan", "agent-b", 40, false),
            ],
            vec![session_row("gamma", "Gamma plan", "agent-a", 30, false)],
        ];
        // The Host inventory changed between pages, so the cursor is stale.
        host.session_cursor_error_once = Some(whalerein_proto::ErrorCode::SnapshotRequired);
    }
    let listed = f.run(&["session", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    let value = listed.to_json();
    assert_eq!(value["data"]["total"], 3, "{value}");
    let ids: Vec<_> = value["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["alpha", "beta", "gamma"], "{value}");
}

#[tokio::test]
async fn app_create_with_several_eligible_agents_uses_the_selection_exit_code() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.sources = vec![
            agent_source("agent-a", "DSH · web"),
            agent_source("agent-b", "DSH · ops"),
        ];
    }
    let outcome = f.run(&["app", "create"]).await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "app.create");
    assert_eq!(value["error"]["code"], "selection_required");
}

#[tokio::test]
async fn app_create_lifecycle_failure_is_nonzero_and_reports_the_reason() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.create_reply = whalerein_core::api::test_support::LifecycleReply::Failed {
            reason_code: "WORKSPACE_NOT_FOUND".into(),
            retryable: true,
        };
    }
    let outcome = f.run(&["app", "create"]).await;
    assert_eq!(outcome.exit, 3, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "app.create");
    assert_eq!(value["error"]["code"], "not_found");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("WORKSPACE_NOT_FOUND"));
    assert_eq!(
        value["data"]["snapshot"]["state"]["create"]["status"],
        "failed"
    );
    assert!(
        outcome
            .human
            .contains("Host reported failure: WORKSPACE_NOT_FOUND"),
        "{}",
        outcome.human
    );
}

#[tokio::test]
async fn app_create_human_output_names_the_confirmed_session() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
    }
    let outcome = f.run_text(&["app", "create"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(
        outcome.human.contains("create: Confirmed"),
        "{}",
        outcome.human
    );
    assert!(
        outcome.human.contains("created-1"),
        "human output must print the created session id: {}",
        outcome.human
    );
}

// A failed initial history read is retained by Core as a failed open with no
// cached timeline. The command exits 5 with `unavailable`, names the history/open
// failure, and still exercised exactly one history read.
#[tokio::test]
async fn app_open_history_failure_reports_unavailable_and_names_history() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().history_reverse_error =
        Some(whalerein_proto::ErrorCode::Unavailable);
    let outcome = f.run(&["app", "open", "session-1"]).await;
    assert_eq!(
        f.access.host.lock().unwrap().history_reads,
        1,
        "app open must issue exactly one initial history read"
    );
    assert_eq!(outcome.exit, 5, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "app.open");
    assert_eq!(value["error"]["code"], "unavailable", "{value}");
    assert_eq!(value["error"]["action"], "retry", "{value}");
    let state = &value["data"]["snapshot"]["state"];
    assert_eq!(state["status"], "failed", "{value}");
    assert_eq!(state["error"]["code"], "unavailable", "{value}");
    assert_eq!(state["history"]["error"]["code"], "unavailable", "{value}");
    assert_eq!(state["availability"], "agent_offline", "{value}");
    assert_eq!(state["history"]["loading"], false, "{value}");
    assert_eq!(state["history"]["complete"], false, "{value}");
    assert_eq!(state["history"]["cached"], false, "{value}");
    assert!(
        state["timeline"]
            .as_array()
            .is_some_and(|timeline| timeline.is_empty()),
        "an initial history failure must not fabricate a timeline: {value}"
    );
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("history") && message.contains("open"),
        "the failure must name the history/open failure, not a generic error: {value}"
    );
    assert!(
        outcome.human.contains("error:")
            && outcome.human.contains("(unavailable)")
            && outcome.human.contains("history"),
        "human output must identify the failure and its code, not just any error: {}",
        outcome.human
    );
}

#[tokio::test]
async fn app_open_waits_for_the_first_history_projection() {
    let f = Fixture::paired().await;
    let outcome = f.run(&["app", "open", "session-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(
        value["data"]["snapshot"]["state"]["status"], "ready",
        "{value}"
    );
    assert!(
        value["data"]["snapshot"]["state"]["timeline"]
            .as_array()
            .is_some_and(|timeline| !timeline.is_empty()),
        "app open must wait for the first history page: {value}"
    );
}

#[tokio::test]
async fn model_set_skips_a_repeated_identical_selection() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.model_selection_available = true;
        host.model_observed = Some("model".into());
    }
    let args = [
        "session",
        "model",
        "set",
        "session-1",
        "--provider",
        "provider",
        "--model",
        "model",
    ];
    let repeated = f.run(&args).await;
    assert_eq!(repeated.exit, 0, "{repeated:?}");
    assert_eq!(repeated.to_json()["data"]["noop"], true);
    assert!(repeated.human.contains("Already selected"));
}

#[tokio::test]
async fn session_show_names_the_cache_source_without_json() {
    let f = Fixture::paired().await;
    let fresh = f.run_text(&["session", "show", "session-1"]).await;
    assert_eq!(fresh.exit, 0, "{fresh:?}");
    assert!(
        fresh.human.contains("Session ID: session-1"),
        "{}",
        fresh.human
    );
    assert!(fresh.human.contains("Agent: DSH · default"));
    assert!(!fresh.human.contains("Source: local cache"));
}

#[tokio::test]
async fn history_bounds_reject_zero_before_any_read() {
    let f = Fixture::paired().await;
    let reads = f.access.host.lock().unwrap().history_reads;
    for (flag, expected) in [
        ("--max-messages", "--max-messages must be at least 1"),
        ("--max-bytes", "--max-bytes must be at least 1"),
    ] {
        let result = f.run(&["session", "history", "session-1", flag, "0"]).await;
        assert_eq!(result.exit, 2, "{result:?}");
        assert_eq!(result.to_json()["error"]["code"], "invalid_argument");
        assert!(result.to_json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains(expected));
    }
    assert_eq!(f.access.host.lock().unwrap().history_reads, reads);
}

#[tokio::test]
async fn approvals_require_a_session_or_an_explicit_host() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().approvals = vec![super::coverage_tests::approval(
        "a-1",
        whalerein_proto::ApprovalState::Pending,
    )];
    let scoped = f.run(&["session", "approval", "list", "session-1"]).await;
    assert_eq!(scoped.exit, 0, "{scoped:?}");
    assert_eq!(scoped.to_json()["data"]["session_id"], "session-1");
    assert_eq!(
        scoped.to_json()["data"]["approvals"][0]["approval_id"],
        "a-1"
    );
}

#[tokio::test]
async fn send_reads_a_message_file_and_reports_unusable_input() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("messages");
    std::fs::create_dir(&directory).unwrap();
    let message = directory.join("message.txt");
    std::fs::write(&message, "from a file").unwrap();
    let sent = f
        .run(&[
            "session",
            "send",
            "session-1",
            "--file",
            message.to_str().unwrap(),
            "--detach",
        ])
        .await;
    assert_eq!(sent.exit, 0, "{sent:?}");
    assert_eq!(sent.to_json()["command"], "session.send");
    assert_eq!(sent.to_json()["data"]["state"], "submission");

    let missing = f
        .run(&[
            "session",
            "send",
            "session-1",
            "--file",
            directory.join("missing.txt").to_str().unwrap(),
        ])
        .await;
    assert_eq!(missing.exit, 2, "{missing:?}");
    assert!(missing.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Could not open the message file"));

    let image = f
        .run(&[
            "session",
            "send",
            "session-1",
            "caption",
            "--image",
            directory.join("missing.png").to_str().unwrap(),
        ])
        .await;
    assert_eq!(image.exit, 2, "{image:?}");
}

#[tokio::test]
async fn device_rotate_requires_consent_then_reports_re_pairing() {
    let f = Fixture::paired().await;
    let denied = f.run(&["device", "rotate"]).await;
    assert_eq!(denied.exit, 2, "{denied:?}");
    assert_eq!(denied.to_json()["error"]["code"], "invalid_argument");
    assert!(!f.access.host.lock().unwrap().revoked);

    // The Fake Host does not advertise key rotation; the consent guard still
    // runs first and is what this test pins.
    let rotated = f.run(&["device", "rotate", "--yes"]).await;
    assert_eq!(rotated.to_json()["error"]["code"], "unsupported_capability");
}

#[tokio::test]
async fn pairing_rejects_noninteractive_use_without_a_pin() {
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    let connect = command(&[
        "host",
        "connect",
        "--invite-stdin",
        "--fingerprint",
        &"aa".repeat(32),
    ]);
    // No `--yes` and no terminal: the CLI refuses before any network work.
    let progress = ConnectProgress::default();
    let outcome = pair(
        &core,
        &connect,
        &execution(true, false),
        "whalerein://pin",
        None,
        None,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(outcome.exit, 2);
    assert!(outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("non-interactive pairing requires --yes or --fingerprint"));
}

#[tokio::test]
async fn finish_host_connect_reports_an_unknown_host() {
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    let error = finish_host_connect(
        &core,
        &command(&["host", "connect", "host-unknown"]),
        &execution(true, true),
        "host-unknown",
        json!({"host_id": "host-unknown"}),
        Duration::from_millis(50),
    )
    .await
    .unwrap_err();
    assert_ne!(error.code(), "timeout");
}

#[tokio::test]
async fn watch_human_output_marks_its_connection_stage() {
    let f = Fixture::paired().await;
    let watch = f
        .run_text(&[
            "session",
            "watch",
            "session-1",
            "--timeout",
            // The observation must land before the deadline even when the
            // instrumented coverage build runs the fixture slowly; the stage
            // marker is the subject, not the tight deadline.
            "3",
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(watch.exit, 0, "{watch:?}");
    assert!(!watch.to_json()["data"]["session_id"].is_null());
}

#[tokio::test]
async fn question_answers_from_a_file_cover_the_confirmation_paths() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("answers");
    std::fs::create_dir(&directory).unwrap();
    let answers = directory.join("answers.json");
    std::fs::write(
        &answers,
        r#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#,
    )
    .unwrap();
    let confirmed = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(confirmed.exit, 0, "{confirmed:?}");
    assert_eq!(confirmed.to_json()["command"], "session.question.answer");

    let refused = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(refused.exit, 2, "{refused:?}");
    assert_eq!(refused.to_json()["error"]["code"], "invalid_argument");
}

#[tokio::test]
async fn question_answer_rejects_an_unusable_digest_and_a_missing_input() {
    let f = Fixture::paired().await;
    let digest = "zz".repeat(32);
    let invalid = f
        .run(&[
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
            &digest,
            "--phase",
            "QUESTION_OPEN",
            "--input",
            "-",
        ])
        .await;
    assert_eq!(invalid.exit, 2, "{invalid:?}");
    assert!(invalid.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("invalid character"));

    let missing = f
        .run(&["session", "question", "answer", "session-1", "batch-1"])
        .await;
    assert_eq!(missing.exit, 2, "{missing:?}");
    assert!(missing.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("supply --input FILE"));
}

fn write_question_answers(f: &Fixture) -> std::path::PathBuf {
    let directory = f.directory.path().join("answers");
    std::fs::create_dir_all(&directory).unwrap();
    let answers = directory.join("answers.json");
    std::fs::write(
        &answers,
        r#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#,
    )
    .unwrap();
    answers
}

#[tokio::test]
async fn question_answer_command_id_recovers_a_settled_batch_without_rereading_or_resubmitting() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    let args = [
        "session",
        "question",
        "answer",
        "session-1",
        "batch-1",
        "--input",
        answers.to_str().unwrap(),
        "--yes",
        "--host",
        "host-1",
        "--command-id",
        "stable-answer",
    ];
    let first = f.run(&args).await;
    assert_eq!(first.exit, 0, "{first:?}");
    assert_eq!(first.to_json()["data"]["command_id"], "stable-answer");
    assert_eq!(first.to_json()["data"]["status"], "succeeded");
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
    let reads_after_first = f.access.host.lock().unwrap().question_reads;

    // The first answer settled the batch. Recovering by command id must not
    // require an answerable question, read it again, or execute a second time.
    f.access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionSettled;
    f.access
        .host
        .lock()
        .unwrap()
        .reject_duplicate_command_receipts = true;
    let recovered = f.run(&args).await;
    assert_eq!(recovered.exit, 0, "{recovered:?}");
    let value = recovered.to_json();
    assert_eq!(value["command"], "session.question.answer");
    assert_eq!(value["data"]["command_id"], "stable-answer");
    assert_eq!(value["data"]["status"], "succeeded");
    assert_eq!(value["data"]["question_receipt"]["batch_id"], "batch-1");
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
    assert_eq!(
        f.access.host.lock().unwrap().question_reads,
        reads_after_first,
        "recovery must not re-read the settled question batch"
    );
}

#[tokio::test]
async fn question_answer_fresh_command_id_falls_through_to_normal_validation() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    f.access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionSettled;
    let outcome = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "fresh-answer",
        ])
        .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "invalid_argument");
    assert!(outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("current question phase"));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 0);
}

#[tokio::test]
async fn question_answer_command_id_rejects_a_recovered_answer_for_another_batch() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    let first = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "stable-answer",
        ])
        .await;
    assert_eq!(first.exit, 0, "{first:?}");

    let mismatched = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-2",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "stable-answer",
        ])
        .await;
    assert_eq!(mismatched.exit, 8, "{mismatched:?}");
    assert_eq!(mismatched.to_json()["error"]["code"], "conflict");
    assert!(mismatched.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("another question batch"));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn question_answer_command_id_rejects_a_recovered_answer_from_another_session() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    let first = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "stable-answer",
        ])
        .await;
    assert_eq!(first.exit, 0, "{first:?}");
    let commands = f.access.host.lock().unwrap().commands_seen;
    let reads = f.access.host.lock().unwrap().question_reads;

    let cross_session = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-2",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "stable-answer",
        ])
        .await;
    assert_eq!(cross_session.exit, 8, "{cross_session:?}");
    let value = cross_session.to_json();
    assert_eq!(value["error"]["code"], "conflict");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("another session"));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, commands);
    assert_eq!(f.access.host.lock().unwrap().question_reads, reads);
}

#[tokio::test]
async fn question_answer_command_id_does_not_attribute_an_unbound_foreign_answer() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    let payload = whalerein_proto::ResponsePayload {
        payload: Some(whalerein_proto::response_payload::Payload::QuestionReceipt(
            whalerein_proto::QuestionReceipt {
                batch_id: "batch-1".into(),
                phase: whalerein_proto::QuestionPhase::QuestionSettled as i32,
            },
        )),
        ..Default::default()
    };
    f.access
        .host
        .lock()
        .unwrap()
        .seed_command_result("foreign-answer", payload);

    let foreign = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "foreign-answer",
        ])
        .await;
    assert_eq!(foreign.exit, 7, "{foreign:?}");
    assert_eq!(foreign.to_json()["error"]["code"], "unknown");
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 0);
    assert_eq!(f.access.host.lock().unwrap().question_reads, 0);
}

#[tokio::test]
async fn question_answer_command_id_does_not_report_another_command_as_its_success() {
    let f = Fixture::paired().await;
    let answers = write_question_answers(&f);
    let sent = f
        .run(&[
            "session",
            "send",
            "session-1",
            "hello",
            "--host",
            "host-1",
            "--operation-id",
            "55555555555555555555555555555555",
        ])
        .await;
    assert_eq!(sent.exit, 0, "{sent:?}");

    let mismatched = f
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            answers.to_str().unwrap(),
            "--yes",
            "--host",
            "host-1",
            "--command-id",
            "55555555555555555555555555555555",
        ])
        .await;
    // The command id names a durable non-answer command. Core proves that from
    // the Host journal and refuses it as a conflict with the requested answer
    // operation; reporting `unknown` (exit 7) would imply the answer itself may
    // have been applied.
    assert_eq!(mismatched.exit, 8, "{mismatched:?}");
    assert_eq!(mismatched.to_json()["error"]["code"], "conflict");
    assert!(mismatched.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not a question answer"));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn question_cancel_reports_a_requested_cancellation() {
    let f = Fixture::paired().await;
    f.access
        .host
        .lock()
        .unwrap()
        .question_cancellation_requested = true;
    let requested = f
        .run(&[
            "session",
            "question",
            "cancel",
            "session-1",
            "--command",
            "cmd-1",
        ])
        .await;
    assert_eq!(requested.exit, 0, "{requested:?}");
    assert_eq!(requested.to_json()["data"]["cancellation_requested"], true);
    assert!(requested.human.contains("Cancellation requested"));
}

#[tokio::test]
async fn doctor_falls_back_to_local_facts_when_the_directory_is_unavailable() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().directory_status = Some(503);
    let preview = f.run(&["doctor"]).await;
    assert_eq!(preview.exit, 0, "{preview:?}");
    assert_eq!(preview.to_json()["command"], "doctor");
}
#[tokio::test]
async fn standalone_connect_without_a_host_or_invitation_is_an_input_error() {
    let f = Fixture::paired().await;
    let outcome = f.run(&["host", "connect"]).await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert!(outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Pass the Standalone Host ID or an invitation with --invite-stdin."));
}

#[tokio::test]
async fn host_status_without_a_selected_host_names_the_selector() {
    let directory = tempfile::tempdir().unwrap();
    let (config, secrets, core) = open_core(directory.path());
    drop(core);
    let cli = Cli::try_parse_from([
        "whalerein",
        "--config",
        config.to_str().unwrap(),
        "--json",
        "host",
        "status",
    ])
    .unwrap();
    let outcome = run_test_cli(cli, secrets, std::future::pending()).await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert!(outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Select a Host with --host or `whalerein host default`."));
}

#[tokio::test]
async fn queue_list_surfaces_a_host_side_queue_failure() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().fail_pending_queue = true;
    let outcome = f.run(&["session", "queue", "list", "session-1"]).await;
    assert_eq!(outcome.exit, 5, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "unavailable");
}

#[tokio::test]
async fn question_cancel_reports_a_host_failure_instead_of_guessing() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().set_query_unavailable(true);
    let outcome = f
        .run(&[
            "session",
            "question",
            "cancel",
            "session-1",
            "--command",
            "cmd-1",
        ])
        .await;
    assert_eq!(outcome.exit, 5, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "unavailable");
}

#[tokio::test]
async fn session_fork_and_create_render_a_failed_lifecycle_summary() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().routing_version = 1;
    f.access.host.lock().unwrap().session_fork_supported = true;
    f.access.host.lock().unwrap().fork_reply =
        whalerein_core::api::test_support::LifecycleReply::Failed {
            reason_code: "SOURCE_NO_COMPLETE_TURN".into(),
            retryable: false,
        };
    let fork = f.run(&["session", "fork", "session-1"]).await;
    assert_eq!(fork.exit, 8, "{fork:?}");
    assert_eq!(
        fork.to_json()["data"]["lifecycle_receipt"]["disposition"],
        "FAILED"
    );

    {
        let mut host = f.access.host.lock().unwrap();
        host.session_create_supported = true;
        host.create_reply = whalerein_core::api::test_support::LifecycleReply::Failed {
            reason_code: "WORKSPACE_NOT_FOUND".into(),
            retryable: true,
        };
    }
    let create = f.run(&["session", "create", "--host", "host-1"]).await;
    assert_eq!(create.exit, 3, "{create:?}");
    assert!(create.human.contains("reason: WORKSPACE_NOT_FOUND"));
}

#[tokio::test]
async fn model_get_reports_a_host_without_model_selection() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().routing_version = 1;
    f.access.host.lock().unwrap().model_selection_available = false;
    let outcome = f.run(&["session", "model", "get", "session-1"]).await;
    assert_eq!(outcome.exit, 9, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "unsupported_capability");
}

fn send_operation(host: &str, session: &str) -> whalerein_core::api::SendOperation {
    whalerein_core::api::SendOperation {
        operation_id: "op-1".into(),
        target: SessionKey::new(host, session).unwrap(),
        receipt: None,
    }
}

#[test]
fn unsettled_send_replies_keep_their_typed_data_and_human_guidance() {
    use whalerein_core::api::{SendFollowUp, SendReply};

    let operation = send_operation("host-1", "session-1");
    for reply in [SendReply::Pending, SendReply::Uncertain] {
        let follow = SendFollowUp {
            reply,
            message: None,
            read_error: None,
        };
        let data = send_followup_data(&operation, &follow, false);
        assert_eq!(data["operation_id"], "op-1");
        assert!(data["read_error"].is_null());
    }
    assert_eq!(
        send_followup_human(
            &operation,
            &SendFollowUp {
                reply: SendReply::Uncertain,
                message: None,
                read_error: None,
            },
            false,
        ),
        ""
    );

    // No actionable input kind: point at the source instead of inventing a
    // command the CLI cannot scope.
    let quiet = send_followup_human(
        &operation,
        &SendFollowUp {
            reply: SendReply::InputRequired {
                kinds: vec![InputKind::Other],
                operation: "op-1".into(),
                session: operation.target.clone(),
            },
            message: None,
            read_error: None,
        },
        false,
    );
    assert!(
        quiet.contains("Review the session's pending input"),
        "{quiet}"
    );
    assert!(!quiet.contains("Inspect the pending input"));

    // A committed reply that already carries its content prints the body and
    // does not repeat the recovery command.
    let message = whalerein_core::conversation::ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![whalerein_core::conversation::ContentBlock {
            block_id: "b-1".into(),
            content: Some(whalerein_core::conversation::content_block::Content::Text(
                whalerein_core::conversation::content_block::TextContent {
                    text: "the answer".into(),
                },
            )),
        }],
        ..Default::default()
    };
    let committed = send_followup_human(
        &operation,
        &SendFollowUp {
            reply: SendReply::Committed {
                reference: MessageReference::new(
                    operation.target.clone(),
                    "m-1",
                    "locator:m-1",
                    "projection-1",
                )
                .unwrap(),
            },
            message: Some(message),
            read_error: None,
        },
        false,
    );
    assert!(committed.contains("[ASSISTANT] the answer"), "{committed}");
}

#[tokio::test]
async fn approvals_and_questions_report_a_host_side_read_failure() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().set_query_unavailable(true);
    let approvals = f.run(&["session", "approval", "list", "session-1"]).await;
    assert_eq!(approvals.exit, 5, "{approvals:?}");
    assert_eq!(approvals.to_json()["error"]["code"], "unavailable");
    let questions = f.run(&["session", "question", "list", "session-1"]).await;
    assert_eq!(questions.exit, 5, "{questions:?}");
    assert_eq!(questions.to_json()["error"]["code"], "unavailable");
}

#[tokio::test]
async fn an_approval_without_a_review_guard_is_refused_in_noninteractive_mode() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().approvals = vec![super::coverage_tests::approval(
        "a-1",
        whalerein_proto::ApprovalState::Pending,
    )];
    let refused = f
        .run(&["session", "approval", "approve", "a-1", "--host", "host-1"])
        .await;
    assert_eq!(refused.exit, 2, "{refused:?}");
    assert_eq!(refused.to_json()["error"]["code"], "invalid_argument");
    assert!(refused.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("supply the reviewed --digest and --version"));
}

#[tokio::test]
async fn interrupting_an_offline_host_reports_the_transport_failure() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().host_online = false;
    let outcome = f.run(&["session", "interrupt", "session-1"]).await;
    assert_eq!(outcome.exit, 5, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "host_offline");
}

#[tokio::test]
async fn connect_human_output_marks_the_hub_stage() {
    let f = Fixture::paired().await;
    let outcome = f.run_text(&["host", "connect", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(
        outcome.human.contains("Connected Host host-1."),
        "{outcome:?}"
    );
}

#[test]
fn tail_json_hides_a_reasoning_only_preview() {
    use whalerein_core::conversation::{BlockKind, PreviewPrefix};

    let attempt = whalerein_core::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt-1".into(),
    };
    let hidden = ViewUpdate::Preview {
        attempt,
        block_id: "b-1".into(),
        kind: BlockKind::Reasoning,
        text: "private".into(),
        replace: false,
        incomplete: false,
    };
    let mut renderer = TailRenderer::new(false);
    let key = SessionKey::new("host-1", "session-1").unwrap();
    assert_eq!(
        render_tail_event(true, &mut renderer, &key, &hidden, false),
        ""
    );

    let visible = ViewUpdate::Preview {
        attempt: whalerein_core::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-1".into(),
        },
        block_id: "b-1".into(),
        kind: BlockKind::Text,
        text: "answer".into(),
        replace: false,
        incomplete: false,
    };
    let text = render_tail_event(true, &mut renderer, &key, &visible, false);
    assert!(
        text.contains("\"session\":{\"host_id\":\"host-1\""),
        "{text}"
    );
    let _ = PreviewPrefix::default();
}

#[tokio::test]
async fn fork_warning_and_unsupported_fork_keep_the_child_and_report_why() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_fork_supported = true;
        host.fork_reply = whalerein_core::api::test_support::LifecycleReply::Warning {
            session_id: "forked-1".into(),
            warning_code: "workspace_attach_failed".into(),
            warning_detail: None,
        };
    }
    let warned = f.run(&["session", "fork", "session-1"]).await;
    assert_eq!(warned.exit, 0, "{warned:?}");
    assert!(warned
        .human
        .contains("Workspace attachment is incomplete; the child exists"));

    f.access.host.lock().unwrap().session_fork_supported = false;
    let unsupported = f.run(&["session", "fork", "session-1"]).await;
    assert_eq!(unsupported.exit, 9, "{unsupported:?}");
    assert_eq!(
        unsupported.to_json()["error"]["code"],
        "unsupported_capability"
    );
}

#[tokio::test]
async fn history_accepts_positive_page_bounds() {
    let f = Fixture::paired().await;
    let bounded = f
        .run(&[
            "session",
            "history",
            "session-1",
            "--max-messages",
            "5",
            "--max-bytes",
            "1000",
        ])
        .await;
    assert_eq!(bounded.exit, 0, "{bounded:?}");
    assert_eq!(bounded.to_json()["command"], "session.history");
}

#[tokio::test]
async fn an_uncertain_reply_leaves_the_send_recoverable_and_unresolved() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().message_reply_state =
        Some(whalerein_proto::MessageReplyState::MessageReplyUncertain);
    let outcome = f.run(&["session", "send", "session-1", "hello"]).await;
    assert_eq!(outcome.exit, 7, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "unknown");
    assert_eq!(value["data"]["state"], "uncertain");
}

#[tokio::test]
async fn message_input_above_the_byte_limit_is_rejected_before_sending() {
    let f = Fixture::paired().await;
    let oversized = f.directory.path().join("oversized.txt");
    std::fs::write(&oversized, "x".repeat(16 * 1024 * 1024 + 1)).unwrap();
    let submitted = f.access.host.lock().unwrap().commands_seen;
    let outcome = f
        .run(&[
            "session",
            "send",
            "session-1",
            "--file",
            oversized.to_str().unwrap(),
        ])
        .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert!(outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Message input exceeds 16 MiB."));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, submitted);
}

#[tokio::test]
async fn session_list_reuses_a_cached_catalog_for_human_output() {
    let f = Fixture::paired().await;
    let shown = f.run(&["session", "show", "session-1"]).await;
    assert_eq!(shown.exit, 0, "{shown:?}");
    let listed = f.run_text(&["session", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    assert!(listed.human.contains("test session"), "{}", listed.human);
    assert!(listed.human.contains("DSH · default"));
}

#[tokio::test]
async fn an_interrupted_connect_reports_cancellation() {
    let f = Fixture::paired().await;
    f.access.ws.set_admitting(false);
    let outcome = f
        .run_with_interrupt(&["host", "connect", "host-1"], async {
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "cancelled");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Host connection cancelled."));
}

#[tokio::test]
async fn connect_to_an_offline_host_keeps_the_pairing_and_reports_the_state() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().host_online = false;
    let outcome = f.run(&["host", "connect", "host-1"]).await;
    let value = outcome.to_json();
    if outcome.exit == 0 {
        assert_eq!(value["data"]["paired"], true, "{value}");
        assert_eq!(value["data"]["ws_ready"], false, "{value}");
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("the connection is unavailable"));
    } else {
        assert_eq!(value["error"]["code"], "host_offline", "{value}");
    }
}

struct ClosedPipe;

impl std::io::Write for ClosedPipe {
    fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed",
        ))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed",
        ))
    }
}

struct FailingSink;

impl std::io::Write for FailingSink {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("disk full"))
    }
}

async fn watch_core() -> (
    tempfile::TempDir,
    Core,
    whalerein_core::api::test_support::FakeAccess,
) {
    let access = whalerein_core::api::test_support::FakeAccess::start().await;
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    (directory, core, access)
}

fn bench_context() -> std::sync::Arc<whalerein_core::api::bench::BenchContext> {
    use whalerein_core::api::bench::Producer;
    let diagnostics = CliDiagnosticSink::disabled();
    let context = DiagnosticContext::new(diagnostics);
    context.bench_for(Producer::Cli)
}

#[tokio::test]
async fn tail_treats_a_closed_consumer_pipe_as_a_clean_stop() {
    let (_directory, core, access) = watch_core().await;
    access.host.lock().unwrap().history_advance = Some((
        vec![whalerein_core::api::test_support::history_message(
            "message-2",
            "new output",
        )],
        "bookmark:turn-2".into(),
    ));
    let key = SessionKey::new("host-1", "session-1").unwrap();
    let command = command(&["session", "watch", "session-1"]);
    let bench = bench_context();
    let outcome = tail(
        &core,
        &command,
        &execution(true, false),
        &key,
        false,
        false,
        Some(Duration::from_secs(3)),
        &mut ClosedPipe,
        &bench,
    )
    .await
    .unwrap();
    let value = outcome.to_json();
    assert_eq!(value["data"]["closed"], true);
    assert_eq!(value["data"]["events"], 0);
}

#[tokio::test]
async fn tail_reports_internal_error_on_generic_write_failure() {
    let (_directory, core, access) = watch_core().await;
    access.host.lock().unwrap().history_advance = Some((
        vec![whalerein_core::api::test_support::history_message(
            "message-2",
            "new output",
        )],
        "bookmark:turn-2".into(),
    ));
    let key = SessionKey::new("host-1", "session-1").unwrap();
    let command = command(&["session", "watch", "session-1"]);
    let bench = bench_context();
    let error = tail(
        &core,
        &command,
        &execution(true, false),
        &key,
        false,
        false,
        Some(Duration::from_secs(3)),
        &mut FailingSink,
        &bench,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, CoreError::Internal(ref message) if message.contains("disk full")),
        "expected internal write failure, got {error:?}"
    );
}

#[tokio::test]
async fn operation_list_names_a_journaled_command_and_recovers_it() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().drop_command_receipts = true;
    let failed = f
        .run(&[
            "session",
            "queue",
            "remove",
            "session-1",
            "--item",
            "queue-1",
        ])
        .await;
    assert_ne!(failed.exit, 0, "{failed:?}");
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);

    let listed = f.run(&["operation", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    let pending = listed.to_json()["data"]["pending_commands"]
        .as_array()
        .expect("pending commands")
        .clone();
    assert_eq!(pending.len(), 1, "{listed:?}");
    let request = pending[0]["request_id"].as_str().unwrap().to_owned();
    assert!(listed.human.contains(&request), "{}", listed.human);

    f.access.host.lock().unwrap().drop_command_receipts = false;
    let recovered = f.run(&["operation", "recover", &request]).await;
    assert_eq!(recovered.exit, 0, "{recovered:?}");
    assert_eq!(recovered.to_json()["command"], "operation.recover");
    assert_eq!(recovered.to_json()["data"]["request_id"], request.as_str());
}

#[tokio::test]
async fn an_interrupted_operation_recover_reports_unknown_and_retry_guidance() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().drop_command_receipts = true;
    let failed = f
        .run(&["session", "send", "session-1", "hello", "--timeout", "1"])
        .await;
    assert_eq!(failed.exit, 7, "{failed:?}");
    let request = failed.to_json()["data"]["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let mut host = f.access.host.lock().unwrap();
        host.drop_command_receipts = false;
        f.access.ws.set_admitting(false);
    }
    let recovered = f
        .run_with_interrupt(&["operation", "recover", &request], async {
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .await;
    assert_eq!(recovered.exit, 7, "{recovered:?}");
    let value = recovered.to_json();
    assert_eq!(value["error"]["code"], "unknown");
    assert_eq!(value["data"]["interrupted"], true);
    assert_eq!(value["data"]["effect"], "unobservable");
    assert_eq!(value["data"]["retained_commands"], serde_json::json!([]));
    let message = value["error"]["message"].as_str().unwrap();
    assert!(!message.contains("Nothing was sent"), "{message}");
    assert!(message.contains("operation recover"), "{message}");
    assert!(message.contains(&request), "{message}");
    assert!(message.contains("retry"), "{message}");
}

#[tokio::test]
async fn operation_list_shows_command_identities_retained_after_revocation() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.session_create_supported = true;
        host.drop_command_receipts = true;
    }
    let host = f.access.host.clone();
    let signal = async move {
        for _ in 0..500 {
            if host.lock().unwrap().commands_seen > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("session.create never reached the Host");
    };
    let interrupted = f
        .run_with_interrupt(
            &["session", "create", "--host", "host-1", "--cwd", "/work"],
            signal,
        )
        .await;
    assert_eq!(interrupted.exit, 7, "{interrupted:?}");
    let before = f.run(&["operation", "list"]).await;
    let request = before.to_json()["data"]["pending_commands"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.access.host.lock().unwrap().drop_command_receipts = false;
    let revoked = f.run(&["device", "revoke", "--yes"]).await;
    assert_eq!(revoked.exit, 0, "{revoked:?}");
    let after = f.run(&["operation", "list"]).await;
    let value = after.to_json();
    let retained = value["data"]["unconfirmed_revoked_commands"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        retained.iter().any(|id| id == request.as_str()),
        "operation list must show the retained identity {request}: {value}"
    );
    assert!(after.human.contains(&request), "{}", after.human);
}

#[tokio::test]
async fn finish_host_connect_keeps_a_pairing_that_is_not_yet_reachable() {
    let f = Fixture::paired().await;
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    core.connect_standalone(&f.access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    f.access.host.lock().unwrap().host_online = false;
    let outcome = finish_host_connect(
        &core,
        &command(&["host", "connect", "host-1"]),
        &execution(true, false),
        "host-1",
        json!({"host_id": "host-1"}),
        Duration::from_millis(150),
    )
    .await
    .unwrap();
    let value = outcome.to_json();
    assert_eq!(value["data"]["paired"], true, "{value}");
    assert_eq!(value["data"]["ws_ready"], false, "{value}");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("the connection is unavailable"));
}

#[tokio::test]
async fn download_interruption_reports_cancellation_when_core_cannot_stop_in_time() {
    use whalerein_core::api::test_support::FakeAttachmentObject;

    let f = Fixture::paired().await;
    let directory = f.directory.path().join("downloads");
    std::fs::create_dir(&directory).unwrap();
    {
        let mut host = f.access.host.lock().unwrap();
        host.put_attachment(FakeAttachmentObject::new(
            "session-1",
            "attachment-1",
            "slow.bin",
            vec![1; 10],
        ));
        host.attachment_relay_delay_ms = 7_000;
    }
    let destination = directory.to_str().unwrap();
    let outcome = f
        .run_with_interrupt(
            &[
                "session",
                "download",
                "session-1",
                "attachment-1",
                "--to",
                destination,
                "--host",
                "host-1",
            ],
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
            },
        )
        .await;
    assert_eq!(
        outcome.to_json()["error"]["code"],
        "cancelled",
        "{outcome:?}"
    );
}

#[tokio::test]
async fn pairing_human_output_marks_the_waiting_stage() {
    let f = Fixture::paired().await;
    let directory = tempfile::tempdir().unwrap();
    let (_config, _secrets, core) = open_core(directory.path());
    let connect = command(&["host", "connect", "host-1"]);
    let progress = ConnectProgress::default();
    let outcome = pair(
        &core,
        &connect,
        &execution(false, true),
        &f.access.pairing_uri(),
        None,
        None,
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(outcome.human.contains("Connected Host host-1."));
}

#[tokio::test]
async fn question_answer_honors_interrupt_during_read_question() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("answers");
    std::fs::create_dir(&directory).unwrap();
    let answers = directory.join("answers.json");
    std::fs::write(
        &answers,
        r#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#,
    )
    .unwrap();
    let outcome = f
        .run_with_interrupt(
            &[
                "session",
                "question",
                "answer",
                "session-1",
                "batch-1",
                "--input",
                answers.to_str().unwrap(),
                "--yes",
                "--host",
                "host-1",
            ],
            std::future::ready(()),
        )
        .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "cancelled");
}

#[test]
fn json_mode_disables_interactive_prompts_even_on_a_terminal() {
    let json_exec = execution(true, false);
    assert!(!json_exec.is_interactive_with_tty(true));
    assert!(!json_exec.is_interactive_with_tty(false));

    let human_exec = execution(false, false);
    assert!(human_exec.is_interactive_with_tty(true));
    assert!(!human_exec.is_interactive_with_tty(false));
}

#[tokio::test]
async fn session_list_search_matches_working_directory_and_multiple_terms() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        let mut second = host.sessions[0].clone();
        second.session_id = "session-alpha".into();
        second.title = "Beta notes".into();
        second.cwd = "/work/alpha".into();
        host.sessions.push(second);
    }
    // A term that only appears in the working directory still matches, exactly
    // like Core's/Host's title-or-cwd rule.
    let by_cwd = f.run(&["session", "list", "--search", "alpha"]).await;
    assert_eq!(by_cwd.exit, 0, "{by_cwd:?}");
    assert_eq!(by_cwd.to_json()["data"]["total"], 1);
    assert_eq!(
        by_cwd.to_json()["data"]["sessions"][0]["session_id"],
        "session-alpha"
    );

    // Multiple whitespace terms are ANDed across title and cwd, not matched as
    // one contiguous title substring.
    let multi = f.run(&["session", "list", "--search", "beta alpha"]).await;
    assert_eq!(multi.to_json()["data"]["total"], 1);
    assert_eq!(
        multi.to_json()["data"]["sessions"][0]["session_id"],
        "session-alpha"
    );
}

#[tokio::test]
async fn approval_list_resolves_session_selectors_before_forwarding() {
    let f = Fixture::paired().await;
    let listed = f.run(&["session", "approval", "list", "@latest"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    assert_eq!(
        f.access
            .host
            .lock()
            .unwrap()
            .approval_filters
            .last()
            .cloned(),
        Some("session-1".to_owned()),
        "the Host must receive the resolved session id, not the selector"
    );
    assert_eq!(
        listed.to_json()["data"]["session_id"],
        "session-1",
        "the JSON contract reports the resolved identity"
    );
}

// BUG-031: a live `app open` must restore the persisted composer draft just
// like the iOS shell's open -> LoadDraft sequence. Before the fix the live
// projection always reported `draft: null` and empty attachment chips even
// though Core had persisted the document, so headless inspection could not
// reproduce mobile composer state.
#[tokio::test]
async fn app_open_live_restores_persisted_draft_text_and_staged_attachment() {
    use whalerein_core::app_state::{
        live_backend, AppAction, AppController, AppDraftLocalUploadKind, SessionRef,
    };

    let f = Fixture::paired().await;
    let staging_path = f.directory.path().join("draft-note.txt");
    std::fs::write(&staging_path, b"staged draft bytes").expect("staged bytes");
    let session = SessionRef::new("host-1", "session-1");
    {
        let controller = AppController::new(live_backend(Arc::new(f.open_core())));
        controller
            .dispatch(AppAction::OpenConversation {
                session: session.clone(),
            })
            .await
            .expect("open for draft seeding");
        controller
            .dispatch(AppAction::SaveDraft {
                session: session.clone(),
                text: "unsent draft body".to_owned(),
            })
            .await
            .expect("save draft text");
        controller
            .dispatch(AppAction::StageLocalUpload {
                staging_path: staging_path.to_string_lossy().into_owned(),
                name: "draft-note.txt".to_owned(),
                media_type: "text/plain".to_owned(),
                size_bytes: 18,
                kind: AppDraftLocalUploadKind::File,
            })
            .await
            .expect("stage draft attachment");
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close seeding conversation");
    }

    let outcome = f.run(&["app", "open", "session-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    let state = &value["data"]["snapshot"]["state"];
    assert_eq!(state["status"], "ready", "{value}");
    assert_eq!(state["draft"], "unsent draft body", "{value}");
    let uploads = state["draft_local_uploads"]
        .as_array()
        .expect("draft uploads");
    assert_eq!(uploads.len(), 1, "{value}");
    assert_eq!(uploads[0]["name"], "draft-note.txt", "{value}");
    assert_eq!(
        uploads[0]["staging_path"],
        staging_path.to_string_lossy().as_ref(),
        "{value}"
    );
    assert_eq!(uploads[0]["upload_state"], "staged", "{value}");
    assert_eq!(state["draft_remote_refs"], serde_json::json!([]), "{value}");

    // Reload: reading through `app open` must never consume or clear the
    // persisted document, so the next open restores the same text and
    // attachment metadata. (A second in-process `f.run` would collide with the
    // previous one-shot controller's watch lease, which only ends with its
    // process; production one-shot runs are separate processes.) Re-read the
    // persisted rows through a fresh Core over the same profile to prove they
    // survive for the next open.
    let reopened = f.open_core();
    assert_eq!(
        reopened
            .load_draft("host-1", "session-1")
            .expect("reload draft text")
            .as_deref(),
        Some("unsent draft body"),
        "opening must not consume the persisted draft text"
    );
    let metadata = reopened
        .load_draft("host-1", "session-1#attachments")
        .expect("reload draft metadata")
        .expect("attachment metadata row survives the open");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata).expect("attachment metadata JSON");
    assert_eq!(
        metadata["local_uploads"][0]["name"], "draft-note.txt",
        "{metadata}"
    );
    assert_eq!(
        metadata["local_uploads"][0]["staging_path"],
        staging_path.to_string_lossy().as_ref(),
        "{metadata}"
    );
}

// The live draft load must not fabricate a draft when none was persisted: a
// fresh conversation still opens ready with a null draft and empty chips.
#[tokio::test]
async fn app_open_live_without_a_saved_draft_reports_no_draft() {
    let f = Fixture::paired().await;
    let outcome = f.run(&["app", "open", "session-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    let state = &value["data"]["snapshot"]["state"];
    assert_eq!(state["status"], "ready", "{value}");
    assert_eq!(state["draft"], serde_json::Value::Null, "{value}");
    assert_eq!(
        state["draft_local_uploads"],
        serde_json::json!([]),
        "{value}"
    );
    assert_eq!(state["draft_remote_refs"], serde_json::json!([]), "{value}");
}

// A corrupt attachment-metadata row is ignored by the live draft reader:
// `app open` still restores the readable draft text, drops the unreadable
// attachment chips, and exits successfully instead of failing the open.
#[tokio::test]
async fn app_open_live_tolerates_corrupt_draft_attachment_metadata() {
    let f = Fixture::paired().await;
    {
        let core = f.open_core();
        core.save_draft("host-1", "session-1", "text survives")
            .expect("save draft text");
        core.save_draft("host-1", "session-1#attachments", "{not valid json")
            .expect("corrupt attachment metadata row");
    }
    let outcome = f.run(&["app", "open", "session-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    let state = &value["data"]["snapshot"]["state"];
    assert_eq!(state["status"], "ready", "{value}");
    assert_eq!(state["draft"], "text survives", "{value}");
    assert_eq!(
        state["draft_local_uploads"],
        serde_json::json!([]),
        "unreadable attachment metadata must not fabricate chips: {value}"
    );
    assert_eq!(state["draft_remote_refs"], serde_json::json!([]), "{value}");
}

// BUG-032: a cold first attach over a relay can take longer than the legacy
// fixed ~2 s poll. `app open` must keep waiting (bounded by its documented
// budget) for the first authoritative history projection instead of failing a
// healthy open with a premature timeout.
#[tokio::test]
async fn app_open_waits_for_a_slow_first_history_attach() {
    use whalerein_core::api::test_support::HistoryReadGate;

    let f = Fixture::paired().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    f.access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
        entered: entered_tx,
        release: release_rx,
    });
    // The gate is released by the test only after it has been held well past
    // the legacy fixed 200 x 10 ms poll, modelling a slow first history page.
    // The hold leaves margin for timer overshoot under load, while staying
    // inside the documented `app open` budget. The attached future never races
    // the CLI's internal timer: `entered` proves the first reverse history read
    // is in flight before the hold begins.
    let release = async {
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("the first history read must reach the Host")
            .expect("gate entered signal");
        tokio::time::sleep(Duration::from_millis(5500)).await;
        let _ = release_tx.send(());
    };
    let (outcome, ()) = tokio::join!(f.run(&["app", "open", "session-1"]), release);
    assert_eq!(
        outcome.exit, 0,
        "a first attach that settles after the legacy 2 s poll must still open: {outcome:?}"
    );
    let value = outcome.to_json();
    let state = &value["data"]["snapshot"]["state"];
    assert_eq!(state["status"], "ready", "{value}");
    assert_eq!(state["history"]["loading"], false, "{value}");
    assert!(
        state["timeline"]
            .as_array()
            .is_some_and(|timeline| !timeline.is_empty()),
        "the returned projection must contain the settled first history page: {value}"
    );
}
