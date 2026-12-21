use super::*;
use clap::Parser;
use whalerein_core::api::{test_support::FakeAccess, ClientConfig, MemorySecretStore};

async fn execute(
    config: &std::path::Path,
    secrets: Arc<dyn SecretStore>,
    args: &[&str],
) -> CliOutcome {
    let config = config.to_str().expect("fixture path");
    let cli = Cli::try_parse_from(
        ["whalerein", "--config", config, "--json"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .unwrap();
    run_test_cli(cli, secrets, std::future::pending()).await
}

#[tokio::test]
async fn host_connect_waits_for_ws_and_timeout_keeps_the_pairing() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets.clone()).unwrap();
    let access = FakeAccess::start().await;
    let paired = core
        .connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let host = paired.host_id;
    let command = Command::Connect {
        host: Some(host.clone()),
        invite_stdin: false,
        fingerprint: None,
        name: None,
    };
    let cli = Execution {
        host: None,
        json: true,
        yes: false,
        show_reasoning: false,
    };
    access.ws.set_admitting(false);

    let timeout = finish_host_connect(
        &core,
        &command,
        &cli,
        &host,
        json!({"host_id": host}),
        Duration::from_millis(75),
    )
    .await
    .unwrap();
    assert_eq!(timeout.to_json()["error"]["code"], "timeout");
    assert_eq!(timeout.to_json()["data"]["paired"], true);
    assert_eq!(timeout.to_json()["data"]["ws_ready"], false);
    assert!(timeout
        .render()
        .contains("Retry `whalerein host connect host-1`"));
    assert_eq!(core.default_host().unwrap().as_deref(), Some(host.as_str()));
    drop(core);

    access.ws.set_admitting(true);
    let retried = execute(&config, secrets, &["host", "connect", &host]).await;
    assert_eq!(retried.exit, 0, "{retried:?}");
    assert_eq!(retried.to_json()["data"]["ws_ready"], true);
    assert!(retried.render().contains("Run `whalerein agent list`"));
}

#[tokio::test]
async fn bounded_watch_reports_host_offline() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = FakeAccess::start().await;
    let core = Core::open(&config, secrets.clone()).unwrap();
    core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();

    access.host.lock().unwrap().host_online = false;
    let watch = execute(
        &config,
        secrets,
        &[
            "session",
            "watch",
            "session-1",
            "--host",
            "host-1",
            "--once",
            "--timeout",
            "3",
        ],
    )
    .await;
    assert_eq!(
        watch.to_json()["error"]["code"],
        "host_offline",
        "{watch:?}"
    );
}

#[tokio::test]
async fn grouped_commands_use_one_open_instance_and_exact_send_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = FakeAccess::start().await;
    let core = Core::open(&config, secrets.clone()).unwrap();
    core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();

    let status = execute(&config, secrets.clone(), &["status"]).await;
    assert_eq!(status.exit, 0, "{status:?}");
    assert_eq!(status.to_json()["data"]["device_access"], "ready");
    assert_eq!(status.to_json()["data"]["default_host"], "host-1");

    let hosts = execute(&config, secrets.clone(), &["host", "list"]).await;
    assert_eq!(hosts.to_json()["data"]["hosts"][0]["host_id"], "host-1");
    let sessions = execute(&config, secrets.clone(), &["session", "list"]).await;
    assert_eq!(
        sessions.to_json()["data"]["sessions"][0]["session_id"],
        "session-1"
    );

    let read = execute(
        &config,
        secrets.clone(),
        &["session", "show", "session-1", "--host", "host-1"],
    )
    .await;
    assert_eq!(read.to_json()["data"]["target"]["host_id"], "host-1");
    access.host.lock().unwrap().omit_next_command_response_body = true;
    let sent = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "send",
            "session-1",
            "fixture message",
            "--timeout",
            "5",
        ],
    )
    .await;
    assert_eq!(sent.exit, 0, "{sent:?}");
    let data = sent.to_json()["data"].clone();
    assert_eq!(data["reply"]["state"], "committed");
    assert!(data["reply"]["reference"].is_string(), "{data}");
    assert_eq!(data["message"]["message_id"], "message-1");
    assert_eq!(data["read_error"], serde_json::Value::Null);
    assert_eq!(data["receipt"]["message_id"], "message-1");
    let operation = data["operation_id"].as_str().unwrap();
    let commands_seen = access.host.lock().unwrap().commands_seen;
    let recovered = execute(
        &config,
        secrets.clone(),
        &["operation", "recover", operation],
    )
    .await;
    assert_eq!(recovered.exit, 0, "{recovered:?}");
    assert_eq!(recovered.to_json()["data"]["reply"]["state"], "committed");
    assert_eq!(
        recovered.to_json()["data"]["message"]["message_id"],
        "message-1"
    );
    assert_eq!(recovered.to_json()["data"]["receipt"], data["receipt"]);
    assert_eq!(access.host.lock().unwrap().commands_seen, commands_seen);

    let detached = execute(
        &config,
        secrets.clone(),
        &["session", "send", "session-1", "fixture detach", "--detach"],
    )
    .await;
    assert_eq!(detached.to_json()["data"]["state"], "submission");
    assert!(detached.to_json()["data"]["reply"].is_null());

    let missing_host = execute(
        &config,
        secrets.clone(),
        &["session", "show", "session-1", "--host", "unknown"],
    )
    .await;
    assert_eq!(missing_host.to_json()["error"]["code"], "not_found");
    let no_consent = execute(&config, secrets, &["device", "forget"]).await;
    assert_eq!(no_consent.exit, 2);
    assert_eq!(core.default_host().unwrap().as_deref(), Some("host-1"));
}

#[test]
fn timeout_seconds_are_exact_and_bounded() {
    for (input, milliseconds) in [("1", 1000), ("0.001", 1), ("0.125", 125), ("3.5", 3500)] {
        assert_eq!(
            parse_timeout_seconds(input),
            Ok(Duration::from_millis(milliseconds))
        );
    }
    for input in ["-1", "0", "1.0001", "NaN", "1e2", "2147484"] {
        assert!(parse_timeout_seconds(input).is_err(), "{input}");
    }
}

#[tokio::test]
async fn grouped_advanced_session_controls_preserve_native_guards() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = 1;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets.clone()).unwrap();
    let paired = core
        .connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let device_id = paired.device_id;
    let approve_target = whalerein_core::api::test_support::live_approval(
        "approval-1",
        "session-1",
        whalerein_proto::ApprovalState::Pending,
        3,
        9,
    );
    let reject_target = whalerein_core::api::test_support::live_approval(
        "approval-2",
        "session-1",
        whalerein_proto::ApprovalState::Pending,
        4,
        9,
    );
    let approve_digest = hex::encode(&approve_target.digest);
    let reject_digest = hex::encode(&reject_target.digest);
    access.host.lock().unwrap().approvals = vec![approve_target, reject_target];

    let catalog = execute(
        &config,
        secrets.clone(),
        &["session", "models", "--host", "host-1"],
    )
    .await;
    assert_eq!(catalog.exit, 0);
    assert_eq!(
        catalog.to_json()["data"]["default_selection"]["model"],
        "model"
    );
    let read = execute(
        &config,
        secrets.clone(),
        &["session", "model", "get", "session-1"],
    )
    .await;
    assert_eq!(read.exit, 0);
    assert!(read.to_json()["data"]["pending"].is_null());
    let selected = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "model",
            "set",
            "session-1",
            "--provider",
            "provider",
            "--model",
            "model",
        ],
    )
    .await;
    assert_eq!(selected.exit, 0);
    assert_eq!(
        selected.to_json()["data"]["model_selection"]["default_persistence"],
        "unconfirmed"
    );
    assert!(selected.render().contains("provider: provider"));
    assert!(selected.render().contains("model: model"));
    assert!(selected
        .render()
        .contains("effect: session_and_source_default_attempt"));
    assert!(selected
        .render()
        .contains("default persistence: unconfirmed"));
    access.host.lock().unwrap().routing_version = 0;
    let waited = execute(
        &config,
        secrets.clone(),
        &["session", "wait", "session-1", "--timeout", "3.000"],
    )
    .await;
    assert_eq!(waited.exit, 0);
    assert!(waited.human.contains("Idle"));
    assert_eq!(waited.to_json()["data"]["reason"], "idle");
    assert_eq!(waited.to_json()["data"]["state"]["queue_available"], false);
    let default_wait = execute(&config, secrets.clone(), &["session", "wait", "session-1"]).await;
    assert_eq!(default_wait.exit, 0);
    assert_eq!(default_wait.to_json()["data"]["reason"], "idle");
    // Base operations still work against a peer that reports no routed
    // version, but every routed operation refuses. Restore the routed peer for
    // the rest of this flow.
    access.host.lock().unwrap().routing_version = 1;
    // A default 30-second wait leaves time for lost-waiter recovery.
    // The Host receives a bounded slice under that same command deadline.
    let slice = access.host.lock().unwrap().wait_last_timeout_ms;
    assert!((1..=5_000).contains(&slice), "wait slice {slice}");
    access.host.lock().unwrap().wait_timeouts = usize::MAX;
    for (extra, exit) in [(false, 0), (true, 7)] {
        // One second leaves room for Host discovery under parallel test load
        // while still proving the timeout-observation contract.
        let mut args = vec!["session", "wait", "session-1", "--timeout", "1"];
        if extra {
            args.push("--fail-on-timeout");
        }
        let outcome = execute(&config, secrets.clone(), &args).await;
        assert_eq!(outcome.exit, exit);
        assert_eq!(outcome.to_json()["data"]["reason"], "timeout");
    }
    access.host.lock().unwrap().wait_timeouts = 0;
    access.host.lock().unwrap().set_query_unavailable(true);
    let transport_failure =
        execute(&config, secrets.clone(), &["session", "wait", "session-1"]).await;
    assert_eq!(transport_failure.to_json()["error"]["code"], "unavailable");
    access.host.lock().unwrap().set_query_unavailable(false);
    let invalid_wait = execute(
        &config,
        secrets.clone(),
        &["session", "wait", "session-1", "--timeout", "0"],
    )
    .await;
    assert_eq!(invalid_wait.exit, 2);
    let queue = execute(
        &config,
        secrets.clone(),
        &["session", "queue", "list", "session-1"],
    )
    .await;
    assert_eq!(queue.exit, 0);
    assert_eq!(queue.to_json()["data"]["items"][0]["item_id"], "queue-1");
    for action in ["edit", "remove", "steer"] {
        let mut args = vec!["session", "queue", action, "session-1", "--item", "queue-1"];
        if action == "edit" {
            args.push("new fixture");
        }
        let result = execute(&config, secrets.clone(), &args).await;
        assert_eq!(result.exit, 0);
        assert_eq!(result.to_json()["data"]["refresh"], "current");
        assert!(!result.to_json().to_string().contains("new fixture"));
    }
    access.host.lock().unwrap().fail_pending_queue = true;
    let result = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "queue",
            "remove",
            "session-1",
            "--item",
            "queue-1",
        ],
    )
    .await;
    assert_eq!(result.exit, 0);
    assert_eq!(result.to_json()["data"]["command"]["status"], "succeeded");
    assert_eq!(result.to_json()["data"]["refresh"], "unavailable");
    access.host.lock().unwrap().fail_pending_queue = false;
    let current = execute(
        &config,
        secrets.clone(),
        &["session", "queue", "list", "session-1"],
    )
    .await;
    assert_eq!(current.exit, 0);
    assert_eq!(current.to_json()["data"]["items"][0]["item_id"], "queue-1");

    let questions = execute(
        &config,
        secrets.clone(),
        &["session", "question", "list", "session-1"],
    )
    .await;
    assert_eq!(questions.exit, 0);
    assert_eq!(
        questions.to_json()["data"]["batches"][0]["batch_id"],
        "batch-1"
    );
    let answer_path = dir.path().join("answer.json");
    std::fs::write(
        &answer_path,
        r#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#,
    )
    .unwrap();
    let answer = execute(
        &config,
        secrets.clone(),
        &[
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
            answer_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(answer.exit, 0, "{answer:?}");
    assert_eq!(
        answer.to_json()["data"]["question_receipt"]["phase"],
        "QUESTION_REPLY_QUEUED"
    );
    let stale = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "question",
            "answer",
            "session-1",
            "missing",
            "--epoch",
            "epoch",
            "--version",
            "1",
            "--digest",
            &"07".repeat(32),
            "--phase",
            "QUESTION_OPEN",
            "--input",
            answer_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(stale.to_json()["error"]["code"], "conflict");
    std::fs::write(&answer_path, "synthetic-private-marker").unwrap();
    let bad = execute(
        &config,
        secrets.clone(),
        &[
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
            answer_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_ne!(bad.exit, 0);
    assert!(!bad
        .to_json()
        .to_string()
        .contains("synthetic-private-marker"));

    let approved = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "approval",
            "approve",
            "approval-1",
            "--digest",
            &approve_digest,
            "--version",
            "3",
        ],
    )
    .await;
    assert_eq!(approved.exit, 0);
    assert_eq!(approved.to_json()["command"], "session.approval.approve");

    let rejected = execute(
        &config,
        secrets.clone(),
        &[
            "session",
            "approval",
            "reject",
            "approval-2",
            "--digest",
            &reject_digest,
            "--version",
            "4",
        ],
    )
    .await;
    assert_eq!(rejected.exit, 0);

    let interrupted = execute(
        &config,
        secrets.clone(),
        &["session", "interrupt", "session-1"],
    )
    .await;
    assert_eq!(interrupted.exit, 0);

    let doctor = execute(&config, secrets.clone(), &["doctor"]).await;
    assert_eq!(doctor.exit, 0);
    assert!(doctor.to_json()["data"]["commands"]["non_terminal"].is_number());
    assert!(doctor.to_json()["data"].get("connection").is_none());
    assert!(doctor.to_json()["data"].get("detail").is_none());

    let export_path = dir.path().join("bundle.json");
    let exported = execute(
        &config,
        secrets.clone(),
        &["doctor", "--export", export_path.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(exported.exit, 0);
    assert!(export_path.exists());
    let bundle = std::fs::read_to_string(&export_path).unwrap();
    assert!(!bundle.contains("continue"));
    assert!(!bundle.contains("test session"));

    let revoked = execute(&config, secrets.clone(), &["device", "revoke", "--yes"]).await;
    assert_eq!(revoked.exit, 0);
    assert_eq!(revoked.to_json()["data"]["revoked"], true);
    assert_eq!(revoked.to_json()["data"]["device_id"], device_id);

    let after = execute(&config, secrets, &["host", "list"]).await;
    assert_eq!(after.exit, 4);
}

#[test]
fn display_name_prefers_an_explicit_name() {
    assert_eq!(display_name(Some("  办公室 ")), "办公室");
    assert_eq!(display_name(Some(" \n ")), computer_name());
    let name = computer_name();
    assert!(!name.is_empty());
    assert!(!name.contains('\n'));
    assert!(hostname_name().is_some());
    assert!(command_stdout("whalerein-missing-command", &[]).is_none());
    assert_eq!(command_stdout("true", &[]), None);
}

#[test]
fn digest_parsing_is_strict() {
    let digest = parse_digest(&"ab".repeat(32)).unwrap();
    assert_eq!(digest, vec![0xab; 32]);
    assert_eq!(
        parse_digest(&format!("sha256:{}", "AB".repeat(32))).unwrap(),
        vec![0xab; 32]
    );
    assert!(parse_digest("abcd").is_err());
    assert!(parse_digest(&"zz".repeat(32)).is_err());
}

#[test]
fn digest_accepts_documented_prefix_and_display_grouping_without_changing_bytes() {
    let expected: Vec<u8> = (0..32).collect();
    let hex = hex::encode(&expected);
    for separator in [" ", ":", "-"] {
        let grouped = hex
            .as_bytes()
            .chunks(4)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join(separator);
        assert_eq!(
            parse_digest(&format!("sha256:{grouped}")).unwrap(),
            expected
        );
    }
    assert!(parse_digest(&"ab".repeat(31)).is_err());
    assert!(parse_digest(&"ab".repeat(33)).is_err());
    assert!(parse_digest(&format!("{}🦀", "ab".repeat(32))).is_err());
}

#[test]
fn digest_rejects_non_hex_garbage_instead_of_silently_discarding_it() {
    for value in [
        format!("!{}", "ab".repeat(32)),
        format!("{}z", "ab".repeat(32)),
        format!("{}{}", "ab".repeat(16), "zab".repeat(16)),
    ] {
        assert!(
            parse_digest(&value).is_err(),
            "non-hex input must be rejected"
        );
    }
}

#[tokio::test]
async fn open_answer_cancellation_retries_and_never_assumes_the_outcome() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let never_answer = || {
        std::future::pending::<whalerein_core::api::CoreResult<whalerein_core::api::CommandHandle>>(
        )
    };
    let calls = AtomicUsize::new(0);
    let result = wait_open_answer(
        never_answer(),
        async {},
        || async { Ok(calls.fetch_add(1, Ordering::SeqCst) > 0) },
        Duration::from_secs(1),
        Duration::from_millis(1),
    )
    .await;
    assert!(matches!(result, OpenAnswerWait::CancellationRequested));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let result = wait_open_answer(
        never_answer(),
        async {},
        || async { Ok(false) },
        Duration::from_millis(5),
        Duration::from_millis(1),
    )
    .await;
    assert!(matches!(result, OpenAnswerWait::CancellationUnconfirmed));
    let result = wait_open_answer(
        async { Err(CoreError::UnknownResult) },
        std::future::pending(),
        || async { Ok(true) },
        Duration::from_secs(1),
        Duration::from_millis(1),
    )
    .await;
    assert!(matches!(
        result,
        OpenAnswerWait::Finished(value, false) if matches!(*value, Err(CoreError::UnknownResult))
    ));
    let result = wait_open_answer(
        async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Err(CoreError::UnknownResult)
        },
        async {},
        std::future::pending,
        Duration::from_secs(1),
        Duration::from_millis(1),
    )
    .await;
    assert!(matches!(
        result,
        OpenAnswerWait::Finished(value, true) if matches!(*value, Err(CoreError::UnknownResult))
    ));
    let result = wait_open_answer(
        async { Err(CoreError::UnknownResult) },
        std::future::pending::<()>(),
        || async { Ok(false) },
        Duration::from_secs(1),
        Duration::from_millis(1),
    )
    .await;
    assert!(matches!(
        result,
        OpenAnswerWait::Finished(value, false) if matches!(*value, Err(CoreError::UnknownResult))
    ));
}

#[test]
fn fingerprint_is_normalized_and_rejected_before_any_network_call() {
    let expected = "ab".repeat(32);
    assert_eq!(parse_fingerprint(&expected).unwrap(), expected);
    let grouped = "AB"
        .repeat(32)
        .as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(parse_fingerprint(&grouped).unwrap(), expected);
    let colon_grouped = format!("sha256:{}ab", "ab:".repeat(31));
    assert_eq!(parse_fingerprint(&colon_grouped).unwrap(), expected);
    for value in ["zz", "", "ab", &"ab".repeat(31), &"ab".repeat(33), "ab cd"] {
        let error = parse_fingerprint(value).unwrap_err();
        assert_eq!(error.code, "invalid_argument", "{value:?}");
        assert!(
            !error.message.contains(value) || value.is_empty(),
            "must not echo the pin: {value:?}"
        );
    }
}

#[test]
fn fork_directory_sentence_covers_success_warning_and_absence() {
    assert_eq!(
        fork_directory_sentence(Some("/work-child"), None),
        " Directory: /work-child."
    );
    assert_eq!(
        fork_directory_sentence(None, Some("unavailable")),
        " The child working directory could not be read (unavailable); the child still exists and must not be retried or deleted."
    );
    assert_eq!(fork_directory_sentence(None, None), "");
    // A hostile directory cannot inject layout or ANSI.
    let hostile = fork_directory_sentence(Some("/tmp\tx\u{1b}[31m"), None);
    assert!(!hostile.contains('\u{1b}'), "{hostile}");
    assert!(hostile.contains("\\t"), "{hostile}");
}

#[test]
fn revocation_warning_names_the_next_step_only_when_retention_is_unverified() {
    let verified = revoke_human(false);
    assert_eq!(
        verified,
        "Revoked this device's grants. Local identity was kept.\n"
    );
    assert!(!verified.contains("operation list"));
    let unverified = revoke_human(true);
    assert!(unverified.contains("Unable to verify"));
    assert!(unverified.contains("whalerein operation list"));
    assert!(unverified.contains("do not reuse the old identity"));
    assert!(unverified.ends_with('\n'));
}

#[tokio::test]
async fn lost_standalone_confirmation_renders_and_recovers_the_exact_operation() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets.clone()).unwrap();
    let access = FakeAccess::start().await;
    let invocation = Execution {
        host: None,
        json: true,
        yes: true,
        show_reasoning: false,
    };
    let command = Command::Connect {
        host: None,
        invite_stdin: true,
        fingerprint: None,
        name: None,
    };
    let progress = ConnectProgress::default();

    let rejected = Box::pin(pair(
        &core,
        &command,
        &invocation,
        &access.pairing_uri(),
        Some("invalid-pin"),
        None,
        &progress,
    ))
    .await
    .unwrap();
    assert_eq!(rejected.exit, 2);
    assert!(!rejected.to_json().to_string().contains("invalid-pin"));

    access.host.lock().unwrap().drop_pair_finish_once = true;
    let result = Box::pin(pair(
        &core,
        &command,
        &invocation,
        &access.pairing_uri(),
        Some(&access.fingerprint()),
        Some("fixture"),
        &progress,
    ))
    .await;
    let uncertain = finish_core_result(&core, &command, None, result);
    assert_eq!(uncertain.exit, 7, "{uncertain:?}");
    let output = uncertain.to_json();
    let operation = output["data"]["operation_id"].as_str().unwrap();
    assert_eq!(output["data"]["host_id"], "host-1");
    assert!(core.default_host().unwrap().is_none());
    assert!(!output.to_string().contains("whalerein://pair"));
    access.host.lock().unwrap().drop_pair_finish_once = false;

    let recovery = execute(
        &config,
        secrets.clone(),
        &["operation", "recover", operation],
    )
    .await;
    assert_eq!(recovery.exit, 0, "{recovery:?}");
    assert_eq!(recovery.to_json()["data"]["operation_id"], operation);
    let selected = execute(&config, secrets, &["host", "default", "host-1"]).await;
    assert_eq!(selected.exit, 0, "{selected:?}");
    assert_eq!(selected.to_json()["data"]["host_id"], "host-1");
}

#[tokio::test]
async fn cloud_rejects_standalone_invitation_and_fresh_logout_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let result = execute(
        &config,
        secrets.clone(),
        &["host", "connect", "--invite-stdin"],
    )
    .await;
    assert_eq!(result.exit, 2, "{result:?}");
    assert!(result.to_json()["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Standalone"));
    let result = execute(&config, secrets, &["logout"]).await;
    assert_eq!(result.exit, 0, "{result:?}");
    assert_eq!(result.to_json()["data"]["signed_out"], true);
    assert!(!temp.path().join("instance").exists());
}

#[test]
fn cloud_revocation_pending_is_reported_as_pending_not_success() {
    let command = Command::Revoke;
    let outcome = cloud_revocation_outcome(
        &command,
        "host-1",
        whalerein_core::api::CloudRevocationOutcome {
            operation_id: "op-1".into(),
            state: whalerein_core::api::CloudRevocationState::RevocationPending,
        },
        "diag-1",
    );
    assert_eq!(outcome.exit, 8, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "revocations_pending");
    assert_eq!(value["error"]["action"], "retry");
    assert_eq!(value["data"]["host_id"], "host-1");
    assert_eq!(value["data"]["revocation"]["state"], "revocation_pending");
    assert!(outcome.render().contains("pending"), "{outcome:?}");
    assert!(outcome.render().contains("host-1"), "{outcome:?}");
}

#[test]
fn cloud_revocation_confirmed_stays_success() {
    let command = Command::Revoke;
    let outcome = cloud_revocation_outcome(
        &command,
        "host-1",
        whalerein_core::api::CloudRevocationOutcome {
            operation_id: "op-1".into(),
            state: whalerein_core::api::CloudRevocationState::Revoked,
        },
        "diag-1",
    );
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(outcome.error.is_none(), "{outcome:?}");
    assert_eq!(outcome.to_json()["data"]["revocation"]["state"], "revoked");
}

#[tokio::test]
async fn app_watch_stops_promptly_on_interrupt() {
    let cli = Cli::try_parse_from([
        "whalerein",
        "--json",
        "app",
        "--scenario",
        "conversation.idle-ready",
        "watch",
        "--seconds",
        "1",
    ])
    .unwrap();
    let signal = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let outcome = tokio::time::timeout(
        Duration::from_millis(400),
        run_test_cli(cli, Arc::new(MemorySecretStore::new()), signal),
    )
    .await
    .expect("app watch must stop promptly on a signal");
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "cancelled");
    assert_eq!(outcome.to_json()["command"], "app.watch");
}

#[tokio::test]
async fn live_app_watch_stops_promptly_on_interrupt() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_standalone_config(temp.path());
    let cli = Cli::try_parse_from([
        "whalerein",
        "--json",
        "--config",
        config.to_str().unwrap(),
        "app",
        "watch",
        "--seconds",
        "2",
    ])
    .unwrap();
    let signal = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let outcome = tokio::time::timeout(
        Duration::from_millis(1500),
        run_test_cli(cli, Arc::new(MemorySecretStore::new()), signal),
    )
    .await
    .expect("live app watch must stop promptly on a signal");
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "cancelled");
    assert_eq!(outcome.to_json()["command"], "app.watch");
}

#[test]
fn app_interrupt_classifies_read_only_and_mutating_actions() {
    let send = crate::cli::AppCommand::Send {
        text: "hello".to_owned(),
        delivery: None,
    };
    let send_command = Command::App {
        scenario: None,
        action: send.clone(),
    };
    let mutating = app_interruption_outcome(&send_command, &send, "diag-1");
    assert_eq!(mutating.exit, 7, "{mutating:?}");
    let value = mutating.to_json();
    assert_eq!(value["error"]["code"], "unknown");
    assert_eq!(value["error"]["action"], "refresh");
    assert_eq!(value["error"]["diagnostic_id"], "diag-1");
    assert_eq!(value["data"]["effect"], "unobservable");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("Do not resend"), "{message}");
    assert!(message.contains("operation list"), "{message}");

    let watch = crate::cli::AppCommand::Watch { seconds: 30.0 };
    let watch_command = Command::App {
        scenario: None,
        action: watch.clone(),
    };
    let read_only = app_interruption_outcome(&watch_command, &watch, "diag-1");
    assert_eq!(read_only.exit, 2, "{read_only:?}");
    let value = read_only.to_json();
    assert_eq!(value["error"]["code"], "cancelled");
    assert!(!value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Do not resend"));
}

#[tokio::test]
async fn watch_timeout_keeps_the_resolved_host_and_session_in_json() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets.clone()).unwrap();
    let access = FakeAccess::start().await;
    Box::pin(core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve()))
        .await
        .unwrap();
    let watched = execute(
        &config,
        secrets,
        &[
            "session",
            "watch",
            "session-1",
            "--once",
            "--timeout",
            "0.05",
        ],
    )
    .await;
    let value = watched.to_json();
    assert_eq!(value["command"], "session.watch");
    assert!(value["error"].is_object(), "{watched:?}");
    assert_eq!(
        value["data"]["target"],
        json!({"host_id": "host-1", "session_id": "session-1"})
    );
}

fn write_standalone_config(dir: &std::path::Path) -> std::path::PathBuf {
    let config = dir.join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    config
}

fn doctor_command(export: Option<std::path::PathBuf>) -> Command {
    Command::Doctor {
        clear_diagnostics: false,
        export,
    }
}

fn execution(yes: bool) -> Execution {
    Execution {
        host: Some("host-1".to_string()),
        json: true,
        yes,
        show_reasoning: false,
    }
}

async fn pair_standalone_host(
    config: &std::path::Path,
    secrets: Arc<dyn SecretStore>,
) -> FakeAccess {
    let access = FakeAccess::start().await;
    let core = Core::open(config, secrets).unwrap();
    Box::pin(core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve()))
        .await
        .unwrap();
    access
}

#[tokio::test]
async fn doctor_without_a_paired_host_captures_local_facts() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    let outcome = execute(&config, secrets, &["doctor"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let data = outcome.to_json();
    assert_eq!(data["data"]["schema"], "whalerein/v1");
    assert!(data["data"]["runtime"].is_null(), "{data}");
    assert!(data["data"]["address"].is_null(), "{data}");
    assert_eq!(data["data"]["commands"]["non_terminal"], 0);
    assert!(!data["data"]["capture_id"].as_str().unwrap().is_empty());
    assert!(outcome
        .render()
        .contains("Host runtime: unavailable (no Host query)"));
}

#[tokio::test]
async fn doctor_export_without_a_paired_host_writes_the_local_capture() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let path = dir.path().join("local-report.json");

    let outcome = execute(
        &config,
        secrets,
        &["doctor", "--export", path.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let bundle: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(bundle["schema"], "whalerein/v1");
    assert!(bundle["report"]["runtime"].is_null(), "{bundle}");
    assert_eq!(
        bundle["fields"],
        serde_json::to_value(whalerein_core::api::ExportManifest::fields()).unwrap()
    );
}

#[tokio::test]
async fn doctor_rejects_an_invalid_export_target_before_host_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let directory = dir.path().join("reports");
    std::fs::create_dir(&directory).unwrap();

    // Unpaired: a Host-resolution-first doctor would report not_paired and
    // hide the invalid destination.
    let outcome = execute(
        &config,
        secrets,
        &["doctor", "--export", directory.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "invalid_argument");
    assert!(directory.is_dir());
}

#[tokio::test]
async fn doctor_export_rejects_a_trailing_slash_target_as_invalid_argument() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    // Unpaired: target validation runs before Host resolution, so this
    // cannot be excused as a degraded-Host fallback.
    let target = dir.path().join("reports");
    let trailing = format!("{}{}", target.display(), std::path::MAIN_SEPARATOR);

    let outcome = execute(
        &config,
        secrets,
        &["doctor", "--export", &trailing, "--yes"],
    )
    .await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "invalid_argument");
    assert!(!target.exists(), "a trailing-slash target created a file");
}

#[tokio::test]
async fn doctor_export_creates_a_new_private_file_without_consent() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let path = dir.path().join("new-report.json");

    // Noninteractive without --yes: a fresh path is one explicit action.
    let outcome = execute(
        &config,
        secrets,
        &["doctor", "--export", path.to_str().unwrap()],
    )
    .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(path.exists());
    let written = std::fs::read(&path).unwrap();
    assert!(written.starts_with(b"{"));
    assert_eq!(
        outcome.to_json()["data"]["capture_id"]
            .as_str()
            .unwrap()
            .len(),
        32
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn doctor_export_requires_consent_before_replacing_a_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let path = dir.path().join("existing-report.json");
    std::fs::write(&path, b"prior contents").unwrap();

    // Noninteractive without --yes refuses and preserves the file.
    let refused = execute(
        &config,
        secrets.clone(),
        &["doctor", "--export", path.to_str().unwrap()],
    )
    .await;
    assert_eq!(refused.exit, 2, "{refused:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"prior contents");

    // Explicit noninteractive consent replaces it atomically.
    let replaced = execute(
        &config,
        secrets,
        &["doctor", "--export", path.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(replaced.exit, 0, "{replaced:?}");
    let written = std::fs::read(&path).unwrap();
    assert_ne!(written, b"prior contents");
    assert!(written.starts_with(b"{"));
}

#[test]
fn export_consent_covers_new_tty_noninteractive_and_prompt_answers() {
    let command = doctor_command(None);
    assert_eq!(
        export_consent(&command, false, false, DiagnosticExportTarget::New, |_| {
            panic!("a new path never prompts")
        })
        .unwrap(),
        DiagnosticExportMode::CreateNew
    );
    assert_eq!(
        export_consent(&command, false, true, DiagnosticExportTarget::New, |_| {
            panic!("a new path never prompts")
        })
        .unwrap(),
        DiagnosticExportMode::CreateNew
    );
    assert!(export_consent(
        &command,
        false,
        false,
        DiagnosticExportTarget::ExistingRegularFile,
        |_| panic!("noninteractive does not read stdin"),
    )
    .is_err());
    assert_eq!(
        export_consent(
            &command,
            false,
            true,
            DiagnosticExportTarget::ExistingRegularFile,
            |_| true,
        )
        .unwrap(),
        DiagnosticExportMode::ReplaceExisting
    );
    let refused = export_consent(
        &command,
        false,
        true,
        DiagnosticExportTarget::ExistingRegularFile,
        |_| false,
    )
    .unwrap_err();
    assert_eq!(refused.error.unwrap().code, "cancelled");
    assert_eq!(
        export_consent(
            &command,
            true,
            false,
            DiagnosticExportTarget::ExistingRegularFile,
            |_| panic!("--yes does not prompt"),
        )
        .unwrap(),
        DiagnosticExportMode::ReplaceExisting
    );
}

#[tokio::test]
async fn doctor_and_export_consume_the_same_captured_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let core = Core::open(&config, secrets).unwrap();
    let snapshot = core.diagnostics_snapshot_for_host("host-1").await.unwrap();

    let preview = doctor(&core, &doctor_command(None), &execution(false), None)
        .await
        .unwrap();
    assert_eq!(preview.exit, 0);
    assert_eq!(
        preview.data.as_ref().unwrap()["capture_id"],
        json!(snapshot.capture_id)
    );

    let path = dir.path().join("shared.json");
    let exported = doctor(
        &core,
        &doctor_command(Some(path.clone())),
        &execution(false),
        Some(&path),
    )
    .await
    .unwrap();
    assert_eq!(exported.exit, 0, "{exported:?}");
    assert_eq!(std::fs::read(&path).unwrap(), snapshot.bytes);
    assert_eq!(
        exported.data.as_ref().unwrap()["capture_id"],
        json!(snapshot.capture_id)
    );
}

#[tokio::test]
async fn doctor_renders_every_host_runtime_section() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let text = outcome.render();
    for section in [
        "Build:",
        "Uptime:",
        "Cloud:",
        "Sources:",
        "Channels:",
        "Watches:",
        "Recent errors:",
    ] {
        assert!(text.contains(section), "missing {section} in {text}");
    }
    let data = outcome.to_json();
    let runtime = &data["data"]["runtime"];
    assert_eq!(runtime["build"]["name"], "whalerein-hub");
    assert_eq!(runtime["cloud"]["state"], "ready");
    assert_eq!(runtime["sources"][0]["product"], "codex");
    assert_eq!(runtime["channels"][0]["id"], "Channel 1");
    assert_eq!(runtime["watches"][0]["id"], "Watch 1");
    assert_eq!(runtime["recent_errors"][0]["code"], "adapter_attach_failed");
}

#[tokio::test]
async fn doctor_redacts_host_supplied_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&whalerein_core::api::test_support::default_runtime_snapshot_json())
            .unwrap();
    snapshot["recent_errors"][0]["message"] =
        json!("adapter attach failed password=hunter2 Authorization: Bearer top-secret");
    access.host.lock().unwrap().runtime_snapshot = Some(snapshot.to_string());

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let rendered = outcome.render();
    let serialized = outcome.to_json().to_string();
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(!rendered.contains("top-secret"), "{rendered}");
    assert!(!serialized.contains("hunter2"), "{serialized}");
    assert!(!serialized.contains("top-secret"), "{serialized}");
    assert!(rendered.contains("[REDACTED]"));
}

#[tokio::test]
async fn doctor_redacts_yaml_block_scalars_with_indentation_indicators() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&whalerein_core::api::test_support::default_runtime_snapshot_json())
            .unwrap();
    let mut indicators = Vec::new();
    for (index, indicator) in ["|2", "|2-", "|-2", "|+2", ">2", ">2+"]
        .into_iter()
        .enumerate()
    {
        indicators.push(format!("password: {indicator}\n  block-secret-{index}\n"));
    }
    snapshot["recent_errors"][0]["message"] = json!(format!(
        "adapter attach failed next=visible\n{}",
        indicators.join("")
    ));
    access.host.lock().unwrap().runtime_snapshot = Some(snapshot.to_string());

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let rendered = outcome.render();
    let serialized = outcome.to_json().to_string();
    for index in 0..indicators.len() {
        let secret = format!("block-secret-{index}");
        assert!(!rendered.contains(&secret), "{secret} leaked: {rendered}");
        assert!(
            !serialized.contains(&secret),
            "{secret} leaked: {serialized}"
        );
    }
    assert!(rendered.contains("next=visible"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

#[tokio::test]
async fn doctor_redacts_a_yaml_block_scalar_with_a_header_comment() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    let secret = "header-comment-block-secret-4b8";
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&whalerein_core::api::test_support::default_runtime_snapshot_json())
            .unwrap();
    snapshot["recent_errors"][0]["message"] = json!(format!(
        "adapter attach failed next=visible\npassword: | # note\n  {secret}\n"
    ));
    access.host.lock().unwrap().runtime_snapshot = Some(snapshot.to_string());

    let outcome = execute(&config, secrets.clone(), &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let human = outcome.render();
    let serialized = outcome.to_json().to_string();
    assert!(!human.contains(secret), "{secret} leaked: {human}");
    assert!(
        !serialized.contains(secret),
        "{secret} leaked: {serialized}"
    );
    assert!(human.contains("next=visible"), "{human}");
    assert!(human.contains("[REDACTED]"), "{human}");

    let path = dir.path().join("doctor-header-comment.json");
    let exported = execute(
        &config,
        secrets,
        &[
            "doctor",
            "--host",
            "host-1",
            "--export",
            path.to_str().unwrap(),
            "--yes",
        ],
    )
    .await;
    assert_eq!(exported.exit, 0, "{exported:?}");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(!written.contains(secret), "{secret} leaked: {written}");
    assert!(written.contains("[REDACTED]"), "{written}");
    let document: serde_json::Value = serde_json::from_str(&written).unwrap();
    let message = document["report"]["runtime"]["recent_errors"][0]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(!message.contains(secret), "{secret} leaked: {message}");
    assert!(message.contains("# note"), "{message}");
}

#[tokio::test]
async fn doctor_json_includes_the_same_sections_as_the_human_summary() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    // Leave one retained failure so the JSON carries the same non-null
    // last_failure section as the human summary.
    let failed = execute(
        &config,
        secrets.clone(),
        &["host", "default", "missing-host"],
    )
    .await;
    assert_eq!(failed.exit, 3, "{failed:?}");

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let human = outcome.render();
    let envelope = outcome.to_json();
    let data = &envelope["data"];
    for section in [
        "hosts",
        "metrics",
        "last_failure",
        "fields",
        "redactions",
        "core_version",
        "protocol_version",
    ] {
        assert!(
            data.get(section).is_some(),
            "JSON data lacks the captured {section} section: {data}"
        );
    }
    assert_eq!(data["protocol_version"], whalerein_proto::PROTOCOL_VERSION);
    assert!(!data["core_version"].as_str().unwrap_or_default().is_empty());
    assert_eq!(data["hosts"][0]["label"], "host-1");
    assert!(data["metrics"].is_array());
    assert!(
        !data["last_failure"]["trace_id"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{data}"
    );
    assert_eq!(
        data["fields"],
        json!(whalerein_core::api::ExportManifest::fields())
    );
    assert_eq!(
        data["redactions"],
        json!(whalerein_core::api::ExportManifest::redactions())
    );
    for section in ["Hosts:", "Metrics:", "Last failure:", "Manifest:"] {
        assert!(
            human.contains(section),
            "missing {section} in the human summary: {human}"
        );
    }
}

#[tokio::test]
async fn doctor_reports_an_explicit_unavailable_host_error() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    access.host.lock().unwrap().set_query_unavailable(true);

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 5, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "unavailable");
    assert!(!outcome.render().contains("Diagnostic snapshot"));
}

#[tokio::test]
async fn doctor_maps_a_runtime_snapshot_schema_mismatch_to_protocol_incompatible() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    access.host.lock().unwrap().runtime_snapshot =
        Some(r#"{"schema_version":1,"generated_at_unix_ms":1}"#.into());

    let outcome = execute(&config, secrets, &["doctor", "--host", "host-1"]).await;
    assert_eq!(outcome.exit, 9, "{outcome:?}");
    assert_eq!(
        outcome.to_json()["error"]["code"],
        "protocol_version_incompatible"
    );
    assert_eq!(outcome.to_json()["error"]["action"], "upgrade");
}

#[tokio::test]
async fn doctor_rejects_an_unsupported_runtime_snapshot_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let access = pair_standalone_host(&config, secrets.clone()).await;
    for version in [1_u64, 999] {
        let mut snapshot: serde_json::Value = serde_json::from_str(
            &whalerein_core::api::test_support::default_runtime_snapshot_json(),
        )
        .unwrap();
        snapshot["schema_version"] = json!(version);
        access.host.lock().unwrap().runtime_snapshot = Some(snapshot.to_string());

        let outcome = execute(&config, secrets.clone(), &["doctor", "--host", "host-1"]).await;
        assert_eq!(outcome.exit, 9, "schema {version}: {outcome:?}");
        assert_eq!(
            outcome.to_json()["error"]["code"],
            "protocol_version_incompatible",
            "schema {version}: {outcome:?}"
        );
        assert_eq!(
            outcome.to_json()["error"]["action"],
            "upgrade",
            "schema {version}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn doctor_rejects_an_explicitly_unauthorized_host_instead_of_degrading() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let path = dir.path().join("must-not-exist.json");

    let outcome = execute(
        &config,
        secrets,
        &[
            "doctor",
            "--host",
            "host-2",
            "--export",
            path.to_str().unwrap(),
            "--yes",
        ],
    )
    .await;
    assert_eq!(outcome.exit, 3, "{outcome:?}");
    assert_eq!(outcome.to_json()["error"]["code"], "not_found");
    assert!(!outcome.render().contains("Diagnostic snapshot"));
    assert!(
        !path.exists(),
        "an explicit unauthorized Host degraded and wrote a capture"
    );
}

#[tokio::test]
async fn a_failed_capture_returns_an_error_and_writes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let core = Core::open(&config, secrets).unwrap();
    core.force_diagnostic_capture_failure_for_tests(true);
    let path = dir.path().join("must-not-exist.json");

    let error = doctor(
        &core,
        &doctor_command(Some(path.clone())),
        &execution(true),
        Some(&path),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "internal");
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn doctor_export_refuses_symlinks_and_directories() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, b"keep me").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = dir.path().join("link.json");
    std::os::unix::fs::symlink(&victim, &link).unwrap();

    let linked = execute(
        &config,
        secrets.clone(),
        &["doctor", "--export", link.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(linked.exit, 2, "{linked:?}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o644
    );

    let directory = dir.path().join("reports");
    std::fs::create_dir(&directory).unwrap();
    let refused = execute(
        &config,
        secrets,
        &["doctor", "--export", directory.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(refused.exit, 2, "{refused:?}");
    assert!(directory.is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_export_preserves_the_existing_diagnostic_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config = write_standalone_config(dir.path());
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let _access = pair_standalone_host(&config, secrets.clone()).await;
    let path = dir.path().join("existing.json");
    std::fs::write(&path, b"prior contents").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

    let failed = execute(
        &config,
        secrets.clone(),
        &["doctor", "--export", path.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_ne!(failed.exit, 0, "{failed:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"prior contents");

    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let succeeded = execute(
        &config,
        secrets,
        &["doctor", "--export", path.to_str().unwrap(), "--yes"],
    )
    .await;
    assert_eq!(succeeded.exit, 0, "{succeeded:?}");
    assert_ne!(std::fs::read(&path).unwrap(), b"prior contents");
}
