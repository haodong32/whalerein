//! Regression tests for CLI contract bugs BP-083..BP-088.
//!
//! Every case drives the public `run_with_interrupt` entry point through the
//! fake Access/Host fixture, so the assertions see the same envelopes and
//! exit codes an operator or script receives.

use super::coverage_tests::{approval, Fixture};
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::test_support::{fake_unknown_status, LifecycleReply};
use whalerein_proto::{ApprovalState, ErrorCode, QuestionPhase};

fn remember_default_host(f: &Fixture) -> std::path::PathBuf {
    let path = f
        .directory
        .path()
        .join("instance")
        .join("state")
        .join("default-host.json");
    assert!(
        path.is_file(),
        "paired fixture should persist its default Host at {}",
        path.display()
    );
    path
}

// ---------------------------------------------------------------------------
// BP-083: `operation recover <id>` must keep UNKNOWN/FAILED lifecycle failure.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patrol_recover_unknown_fork_receipt_stays_uncertain() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_fork_supported = true;
        host.fork_reply = LifecycleReply::Unknown {
            reason_code: "NATIVE_OUTCOME_UNCERTAIN".into(),
            reconcile_mode: "PARENT_SESSION_ID".into(),
            reconcile_key: Some("session-1".into()),
        };
        host.settled_command_status = fake_unknown_status();
    }
    let fork = f
        .run(&["session", "fork", "session-1", "--host", "host-1"])
        .await;
    assert_eq!(fork.exit, 7, "{fork:?}");
    let fork_value = fork.to_json();
    assert_eq!(fork_value["error"]["code"], "unknown", "{fork_value}");
    let request = fork_value["data"]["request_id"]
        .as_str()
        .expect("fork request id")
        .to_owned();
    assert!(
        fork.human.contains(&format!("operation recover {request}")),
        "{}",
        fork.human
    );

    let recover = f.run(&["operation", "recover", &request]).await;
    assert_eq!(recover.exit, 7, "{recover:?}");
    let value = recover.to_json();
    assert_eq!(value["command"], "operation.recover", "{value}");
    assert_eq!(value["error"]["code"], "unknown", "{value}");
    assert_eq!(value["error"]["action"], "refresh", "{value}");
    assert_eq!(value["data"]["request_id"], request.as_str(), "{value}");
    assert_eq!(
        value["data"]["lifecycle_receipt"]["disposition"], "UNKNOWN",
        "{value}"
    );
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("Outcome unknown"), "{message}");
    assert!(message.contains("Do not retry automatically"), "{message}");
    assert!(
        message.contains(&format!("operation recover {request}")),
        "{message}"
    );
    assert!(
        recover.human.contains("Outcome unknown"),
        "{}",
        recover.human
    );
}

#[tokio::test]
async fn patrol_recover_failed_fork_receipt_stays_a_conflict() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_fork_supported = true;
        host.fork_reply = LifecycleReply::Failed {
            reason_code: "SOURCE_NO_COMPLETE_TURN".into(),
            retryable: false,
        };
        host.settled_command_status = fake_unknown_status();
    }
    let fork = f
        .run(&["session", "fork", "session-1", "--host", "host-1"])
        .await;
    assert_eq!(fork.exit, 8, "{fork:?}");
    let fork_value = fork.to_json();
    assert_eq!(fork_value["error"]["code"], "conflict", "{fork_value}");
    let request = fork_value["data"]["request_id"]
        .as_str()
        .expect("fork request id")
        .to_owned();

    let recover = f.run(&["operation", "recover", &request]).await;
    assert_eq!(recover.exit, 8, "{recover:?}");
    let value = recover.to_json();
    assert_eq!(value["command"], "operation.recover", "{value}");
    assert_eq!(value["error"]["code"], "conflict", "{value}");
    assert_eq!(value["error"]["action"], "refresh", "{value}");
    assert_eq!(value["data"]["request_id"], request.as_str(), "{value}");
    assert_eq!(
        value["data"]["lifecycle_receipt"]["disposition"], "FAILED",
        "{value}"
    );
    assert_eq!(
        value["data"]["lifecycle_receipt"]["reason_code"], "SOURCE_NO_COMPLETE_TURN",
        "{value}"
    );
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("failed before any native effect"),
        "{message}"
    );
    assert!(message.contains("SOURCE_NO_COMPLETE_TURN"), "{message}");
    assert!(
        recover.human.contains("failed before any native effect"),
        "{}",
        recover.human
    );
}

#[tokio::test]
async fn patrol_recover_ready_fork_receipt_remains_a_success() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_fork_supported = true;
        host.fork_reply = LifecycleReply::Ready {
            session_id: "forked-1".into(),
        };
        // Drop the immediate receipt so the successful fork leaves a pending
        // command identity that `operation recover` can resolve to READY.
        host.drop_command_receipts = true;
    }
    let fork = f
        .run(&["session", "fork", "session-1", "--host", "host-1"])
        .await;
    assert_ne!(fork.exit, 0, "{fork:?}");
    f.access.host.lock().unwrap().drop_command_receipts = false;
    let listed = f.run(&["operation", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    let pending = listed.to_json()["data"]["pending_commands"]
        .as_array()
        .expect("pending commands")
        .clone();
    assert_eq!(pending.len(), 1, "{listed:?}");
    let request = pending[0]["request_id"]
        .as_str()
        .expect("fork request id")
        .to_owned();
    let recover = f.run(&["operation", "recover", &request]).await;
    assert_eq!(recover.exit, 0, "{recover:?}");
    let value = recover.to_json();
    assert_eq!(value["command"], "operation.recover", "{value}");
    assert!(value["error"].is_null(), "{value}");
    assert_eq!(value["data"]["request_id"], request.as_str(), "{value}");
    assert_eq!(value["data"]["status"], "succeeded", "{value}");
    assert_eq!(
        value["data"]["lifecycle_receipt"]["disposition"], "READY",
        "{value}"
    );
    assert_eq!(
        value["data"]["lifecycle_receipt"]["session_id"], "forked-1",
        "{value}"
    );
    // Successful recovery keeps the historical human receipt rendering.
    assert!(
        recover.human.contains(&format!("request: {request}")),
        "{}",
        recover.human
    );
    assert!(
        recover.human.contains("status: succeeded"),
        "{}",
        recover.human
    );
}

// ---------------------------------------------------------------------------
// BP-084: interrupt during `session question answer --input -` is cancelled.
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod question_stdin_interrupt {
    use super::*;

    /// Serialize the process-wide stdin redirection used by these cases.
    static STDIN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct StdinPipe {
        saved: libc::c_int,
    }

    impl Drop for StdinPipe {
        fn drop(&mut self) {
            unsafe {
                libc::dup2(self.saved, libc::STDIN_FILENO);
                libc::close(self.saved);
            }
        }
    }

    /// Run `session question answer ... --input -` while a writer keeps the
    /// pipe open long after the interrupt fires. Without the interruptible
    /// read the CLI only returns when the writer closes the pipe.
    async fn interrupt_during_stdin_read(phase: QuestionPhase) -> (CliOutcome, Duration, usize) {
        let _lock = STDIN_LOCK.lock().await;
        let f = Fixture::paired().await;
        f.access.host.lock().unwrap().question_phase = phase;

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
        let saved = unsafe { libc::dup(libc::STDIN_FILENO) };
        assert!(saved >= 0, "dup stdin");
        let restore = StdinPipe { saved };
        assert_eq!(
            unsafe { libc::dup2(fds[0], libc::STDIN_FILENO) },
            libc::STDIN_FILENO
        );
        unsafe { libc::close(fds[0]) };
        let write_fd = fds[1];

        let stop_writer = Arc::new(AtomicBool::new(false));
        let writer_stop = stop_writer.clone();
        let written = Arc::new(AtomicBool::new(false));
        let writer_written = written.clone();
        let writer = std::thread::spawn(move || {
            let payload = br#"{"answers":[{"id":"q","selected":["A"],"custom":null}]}"#;
            let mut offset = 0;
            while offset < payload.len() {
                let count = unsafe {
                    libc::write(
                        write_fd,
                        payload[offset..].as_ptr().cast::<libc::c_void>(),
                        payload.len() - offset,
                    )
                };
                assert!(count > 0, "write answer payload");
                offset += count as usize;
            }
            writer_written.store(true, Ordering::SeqCst);
            // Hold the write end open far longer than the bounded poll slice.
            let started = Instant::now();
            while !writer_stop.load(Ordering::SeqCst)
                && started.elapsed() < Duration::from_millis(1_200)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            unsafe { libc::close(write_fd) };
        });

        // The interrupt lands only after the CLI has drained the piped bytes
        // while the writer still holds the write end open: that is exactly the
        // blocking stdin read. FIONREAD is process-wide on the redirected
        // stdin, so it observes the worker's read without depending on timing.
        let interrupt = async move {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !written.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                loop {
                    let mut available: libc::c_int = 0;
                    let result =
                        unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut available) };
                    if result == 0 && available == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("CLI consumed the piped answer input before the interrupt");
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        let started = Instant::now();
        let outcome = f
            .run_with_interrupt(
                &[
                    "session",
                    "question",
                    "answer",
                    "session-1",
                    "batch-1",
                    "--input",
                    "-",
                    "--yes",
                    "--host",
                    "host-1",
                ],
                interrupt,
            )
            .await;
        let elapsed = started.elapsed();
        let commands_seen = f.access.host.lock().unwrap().commands_seen;
        stop_writer.store(true, Ordering::SeqCst);
        writer.join().expect("stdin writer joined");
        drop(restore);
        (outcome, elapsed, commands_seen)
    }

    #[tokio::test]
    async fn patrol_question_answer_open_interrupts_during_stdin_read() {
        let (outcome, elapsed, commands_seen) =
            interrupt_during_stdin_read(QuestionPhase::QuestionOpen).await;
        assert!(
            elapsed < Duration::from_millis(700),
            "open-phase stdin read must stop within the bounded poll slice, took {elapsed:?}: {outcome:?}"
        );
        assert_eq!(
            commands_seen, 0,
            "interrupted input must not submit an answer: {outcome:?}"
        );
        assert_eq!(outcome.exit, 2, "{outcome:?}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "cancelled", "{value}");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cancelled before submission"),
            "{value}"
        );
        assert_ne!(value["error"]["code"], "unknown", "{value}");
    }

    #[tokio::test]
    async fn patrol_question_answer_continued_interrupts_during_stdin_read() {
        let (outcome, elapsed, commands_seen) =
            interrupt_during_stdin_read(QuestionPhase::QuestionContinued).await;
        assert!(
            elapsed < Duration::from_millis(700),
            "continued-phase stdin read must stop within the bounded poll slice, took {elapsed:?}: {outcome:?}"
        );
        assert_eq!(
            commands_seen, 0,
            "interrupted input must not submit an answer: {outcome:?}"
        );
        assert_eq!(outcome.exit, 2, "{outcome:?}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "cancelled", "{value}");
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cancelled before submission"));
        assert_ne!(value["error"]["code"], "unknown", "{value}");
    }
}

// ---------------------------------------------------------------------------
// BP-085: Core-produced uncertain outcomes use `refresh` plus recovery hints.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patrol_uncertain_non_send_commands_report_refresh_and_recovery_guidance() {
    let f = Fixture::paired().await;
    let seeded = approval("request-1", ApprovalState::Pending);
    let digest = hex::encode(&seeded.digest);
    {
        let mut host = f.access.host.lock().unwrap();
        host.routing_version = 1;
        host.model_selection_available = true;
        host.approvals = vec![seeded];
        host.settled_command_status = fake_unknown_status();
    }

    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "interrupt",
            vec!["session", "interrupt", "session-1", "--host", "host-1"],
        ),
        (
            "model set",
            vec![
                "session",
                "model",
                "set",
                "session-1",
                "--provider",
                "provider",
                "--model",
                "model",
                "--host",
                "host-1",
            ],
        ),
        (
            "approve",
            vec![
                "session",
                "approval",
                "approve",
                "request-1",
                "--digest",
                &digest,
                "--version",
                "3",
                "--host",
                "host-1",
            ],
        ),
        (
            "reject",
            vec![
                "session",
                "approval",
                "reject",
                "request-1",
                "--digest",
                &digest,
                "--version",
                "3",
                "--host",
                "host-1",
            ],
        ),
        (
            "queue remove",
            vec![
                "session",
                "queue",
                "remove",
                "session-1",
                "--item",
                "queue-1",
                "--host",
                "host-1",
            ],
        ),
    ];
    for (label, args) in cases {
        let outcome = f.run(&args).await;
        assert_eq!(outcome.exit, 7, "{label}: {outcome:?}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "unknown", "{label}: {value}");
        assert_eq!(
            value["error"]["action"], "refresh",
            "{label}: an uncertain outcome must never invite a blind retry: {value}"
        );
        let message = value["error"]["message"].as_str().unwrap();
        let lower = message.to_ascii_lowercase();
        assert!(
            lower.contains("do not resend") || lower.contains("do not retry"),
            "{label}: guidance must warn against resending: {message}"
        );
        assert!(
            message.contains("whalerein operation list"),
            "{label}: guidance must point at operation list: {message}"
        );
        assert!(
            message.contains("whalerein operation recover <request-id>"),
            "{label}: guidance must point at operation recover: {message}"
        );
        assert!(
            !message.eq_ignore_ascii_case("command result is unknown"),
            "{label}: raw Core message is not guidance: {message}"
        );
        // No operation id may be invented by the CLI for these commands.
        assert!(
            value["data"].get("operation_id").is_none(),
            "{label}: CLI must not invent an operation id: {value}"
        );
    }
}

#[tokio::test]
async fn patrol_uncertain_send_keeps_its_operation_id_contract() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().message_reply_state =
        Some(whalerein_proto::MessageReplyState::MessageReplyUncertain);
    let outcome = f
        .run(&[
            "session",
            "send",
            "session-1",
            "hello",
            "--timeout",
            "2",
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(outcome.exit, 7, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "unknown", "{value}");
    assert_eq!(value["error"]["action"], "refresh", "{value}");
    assert_eq!(value["data"]["state"], "uncertain", "{value}");
    let id = value["data"]["operation_id"]
        .as_str()
        .expect("send operation id");
    assert!(!id.is_empty(), "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("Operation {id} is uncertain")),
        "{message}"
    );
    assert!(
        message.contains(&format!("whalerein operation recover {id}")),
        "{message}"
    );
    assert_eq!(
        value["data"]["target"]["session_id"], "session-1",
        "{value}"
    );
}

// ---------------------------------------------------------------------------
// BP-086: app-local codes are terminal input fixes, never `retry`.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patrol_app_unknown_scenario_reports_fix_input_not_retry() {
    let f = Fixture::paired().await;
    let outcome = f.run(&["app", "--scenario", "nope", "open", "x"]).await;
    assert_eq!(outcome.exit, 9, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "unknown_scenario", "{value}");
    assert_eq!(value["error"]["action"], "fix_input", "{value}");
}

#[tokio::test]
async fn patrol_live_app_send_not_open_reports_fix_input_not_retry() {
    let f = Fixture::paired().await;
    let outcome = f.run(&["app", "send", "hello"]).await;
    assert_eq!(outcome.exit, 2, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "not_open", "{value}");
    assert_eq!(value["error"]["action"], "fix_input", "{value}");
}

// ---------------------------------------------------------------------------
// BP-087: slow Host discovery keeps wait/watch timeout semantics.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patrol_slow_discovery_wait_timeout_stays_an_observation() {
    let f = Fixture::paired().await;
    let default_host = remember_default_host(&f);
    std::fs::remove_file(&default_host).unwrap();
    {
        let mut host = f.access.host.lock().unwrap();
        host.hosts_delay_ms = 2_000;
        host.wait_timeouts = usize::MAX;
    }
    for fail_on_timeout in [false, true] {
        let mut args = vec!["session", "wait", "session-1", "--timeout", "0.3"];
        if fail_on_timeout {
            args.push("--fail-on-timeout");
        }
        let started = Instant::now();
        let outcome = f.run(&args).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1_500),
            "discovery must stay charged to the 0.3s window, took {elapsed:?}: {outcome:?}"
        );
        let value = outcome.to_json();
        assert_eq!(value["command"], "session.wait", "{value}");
        assert_eq!(value["data"]["reason"], "timeout", "{value}");
        assert_eq!(
            value["data"]["state"]["pending_input"],
            serde_json::json!([]),
            "{value}"
        );
        if fail_on_timeout {
            assert_eq!(outcome.exit, 7, "{outcome:?}");
            assert_eq!(value["error"]["code"], "timeout", "{value}");
        } else {
            assert_eq!(outcome.exit, 0, "{outcome:?}");
            assert!(value["error"].is_null(), "{value}");
        }
    }
}

#[tokio::test]
async fn patrol_slow_discovery_watch_timeout_stays_a_clean_stop() {
    let f = Fixture::paired().await;
    let default_host = remember_default_host(&f);
    std::fs::remove_file(&default_host).unwrap();
    f.access.host.lock().unwrap().hosts_delay_ms = 2_000;

    // BP-138/ST2-6: bound every watch shape against the 2s discovery delay so a
    // regression that waits out discovery before returning the clean timeout
    // stop cannot stay green. The charged window is 0.3s; 1.5s leaves generous
    // CI slack while remaining strictly below the 2s discovery delay.
    let watch_started = Instant::now();
    let watch = f
        .run(&["session", "watch", "session-1", "--timeout", "0.3"])
        .await;
    let watch_elapsed = watch_started.elapsed();
    assert!(
        watch_elapsed < Duration::from_millis(1_500),
        "watch must stop at its charged 0.3s window instead of waiting the 2s discovery delay, took {watch_elapsed:?}: {watch:?}"
    );
    assert_eq!(watch.exit, 0, "{watch:?}");
    let value = watch.to_json();
    assert_eq!(value["command"], "session.watch", "{value}");
    assert_eq!(value["data"]["events"], 0, "{value}");
    assert_eq!(value["data"]["session_id"], "session-1", "{value}");
    assert!(value["error"].is_null(), "{value}");

    let until_idle_started = Instant::now();
    let until_idle = f
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "0.3",
        ])
        .await;
    let until_idle_elapsed = until_idle_started.elapsed();
    assert!(
        until_idle_elapsed < Duration::from_millis(1_500),
        "--until-idle watch must stop at its charged 0.3s window instead of waiting the 2s discovery delay, took {until_idle_elapsed:?}: {until_idle:?}"
    );
    assert_eq!(until_idle.exit, 0, "{until_idle:?}");
    let value = until_idle.to_json();
    assert_eq!(value["data"]["events"], 0, "{value}");
    assert_eq!(value["data"]["stop_reason"], "timeout", "{value}");
    assert!(value["error"].is_null(), "{value}");

    let once_started = Instant::now();
    let once = f
        .run(&[
            "session",
            "watch",
            "session-1",
            "--once",
            "--timeout",
            "0.3",
        ])
        .await;
    let once_elapsed = once_started.elapsed();
    assert!(
        once_elapsed < Duration::from_millis(1_500),
        "--once watch must stop at its charged 0.3s window instead of waiting the 2s discovery delay, took {once_elapsed:?}: {once:?}"
    );
    assert_eq!(once.exit, 7, "{once:?}");
    let value = once.to_json();
    assert_eq!(value["error"]["code"], "timeout", "{value}");
}

// ---------------------------------------------------------------------------
// BP-088: history/download recovery hints carry the resolved Host and id.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn patrol_history_recovery_hint_carries_resolved_host_and_session() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().history_forward_error = Some(ErrorCode::SnapshotRequired);
    let outcome = f
        .run(&[
            "session",
            "history",
            "sess",
            "--continuation",
            "stale",
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(outcome.exit, 8, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "snapshot_required", "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("whalerein session history session-1 --host host-1"),
        "hint must use the resolved session id and Host: {message}"
    );
    assert!(
        !message.contains("session history sess`"),
        "hint must not echo the raw selector: {message}"
    );
}

#[tokio::test]
async fn patrol_download_recovery_hint_carries_resolved_host_and_session() {
    let f = Fixture::paired().await;
    let directory = f.directory.path().join("downloads");
    std::fs::create_dir(&directory).unwrap();
    f.access.host.lock().unwrap().put_attachment(
        whalerein_core::api::test_support::FakeAttachmentObject::new(
            "session-1",
            "attachment-1",
            "hello.txt",
            b"hello".to_vec(),
        ),
    );
    f.access.host.lock().unwrap().attachment_unsupported = true;
    let outcome = f
        .run(&[
            "session",
            "download",
            "sess",
            "attachment-1",
            "--to",
            directory.to_str().unwrap(),
            "--host",
            "host-1",
        ])
        .await;
    assert_eq!(outcome.exit, 9, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["error"]["code"], "unsupported_capability", "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("whalerein session history session-1 --host host-1"),
        "download hint must use the resolved session id and Host: {message}"
    );
    assert!(
        !message.contains("session history sess`"),
        "download hint must not echo the raw selector: {message}"
    );
}

#[cfg(test)]
mod signal_pending_tests {
    use super::super::*;

    #[tokio::test]
    async fn patrol_pending_signal_probe_observes_ready_interrupt_without_blocking() {
        let ready = std::future::ready(());
        assert!(
            signal_pending(std::pin::pin!(ready)).await,
            "an already-ready interrupt must be observed before submission"
        );
        let pending = std::future::pending::<()>();
        assert!(
            !signal_pending(std::pin::pin!(pending)).await,
            "a pending interrupt must not block or cancel"
        );
    }
}
