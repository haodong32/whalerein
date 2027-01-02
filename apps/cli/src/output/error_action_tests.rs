//! Output-layer regression tests for CLI contract bugs BP-085..BP-088.

use super::*;
use clap::Parser;
use whalerein_core::app_state::{AppError, ErrorCode as AppErrorCode};

fn command(args: &[&str]) -> Command {
    crate::cli::Cli::try_parse_from(std::iter::once("whalerein").chain(args.iter().copied()))
        .expect("fixture arguments parse")
        .into_command()
        .0
}

fn app_command() -> Command {
    Command::App {
        scenario: None,
        action: crate::cli::AppCommand::Send {
            text: "hello".to_owned(),
            delivery: None,
        },
    }
}

// ---------------------------------------------------------------------------
// BP-085: Core-produced `unknown` uses the CLI refresh action plus guidance.
// ---------------------------------------------------------------------------

#[test]
fn patrol_core_unknown_results_report_refresh_and_recovery_guidance() {
    use whalerein_core::CoreError;

    let cases: Vec<(&str, Command)> = vec![
        ("interrupt", command(&["session", "interrupt", "session-1"])),
        (
            "model set",
            command(&[
                "session",
                "model",
                "set",
                "session-1",
                "--provider",
                "provider",
                "--model",
                "model",
            ]),
        ),
        (
            "approve",
            command(&[
                "session",
                "approval",
                "approve",
                "request-1",
                "--digest",
                &"ab".repeat(32),
                "--version",
                "3",
            ]),
        ),
        (
            "reject",
            command(&[
                "session",
                "approval",
                "reject",
                "request-1",
                "--digest",
                &"ab".repeat(32),
                "--version",
                "3",
            ]),
        ),
        (
            "queue remove",
            command(&[
                "session",
                "queue",
                "remove",
                "session-1",
                "--item",
                "queue-1",
            ]),
        ),
        (
            "generic",
            command(&["session", "create", "--host", "host-1"]),
        ),
    ];
    for (label, command) in cases {
        let outcome = core_error_outcome(&command, CoreError::UnknownResult);
        assert_eq!(outcome.exit, 7, "{label}");
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], "unknown", "{label}: {value}");
        assert_eq!(
            value["error"]["action"], "refresh",
            "{label}: Core's retry action must not leak onto an uncertain outcome: {value}"
        );
        assert_eq!(value["error"]["layer"], "core", "{label}: {value}");
        let message = value["error"]["message"].as_str().unwrap();
        let lower = message.to_ascii_lowercase();
        assert!(
            lower.contains("do not resend") || lower.contains("do not retry"),
            "{label}: {message}"
        );
        assert!(
            message.contains("whalerein operation list"),
            "{label}: {message}"
        );
        assert!(
            message.contains("whalerein operation recover <request-id>"),
            "{label}: {message}"
        );
    }
}

#[test]
fn patrol_model_unknown_keeps_selection_guidance_and_adds_recovery() {
    let outcome = core_error_outcome(
        &command(&[
            "session",
            "model",
            "set",
            "session-1",
            "--provider",
            "provider",
            "--model",
            "model",
        ]),
        whalerein_core::CoreError::UnknownResult,
    );
    let value = outcome.to_json();
    assert_eq!(value["error"]["action"], "refresh", "{value}");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("do not resend"), "{message}");
    assert!(message.contains("model get"), "{message}");
    assert!(message.contains("whalerein operation list"), "{message}");
    assert!(
        message.contains("whalerein operation recover <request-id>"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// BP-086: app-local codes map to explicit non-retry actions; sweep coverage.
// ---------------------------------------------------------------------------

#[test]
fn patrol_app_local_codes_are_input_fixes_not_retries() {
    for (code, expected, exit) in [
        ("not_open", "fix_input", 2u8),
        ("stale_catalog", "fix_input", 2u8),
        ("unknown_scenario", "fix_input", 9u8),
    ] {
        assert_eq!(error_action(code), expected, "error_action({code})");
        let error_code = match code {
            "not_open" => AppErrorCode::NotOpen,
            "stale_catalog" => AppErrorCode::StaleCatalog,
            "unknown_scenario" => AppErrorCode::UnknownScenario,
            other => panic!("unclassified app fixture code {other}"),
        };
        let error = AppError::new(error_code);
        assert_eq!(error.code.as_str(), code);
        let outcome =
            CliOutcome::local_failure(&app_command(), error.code.as_str(), error.to_string(), exit);
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], code, "{value}");
        assert_eq!(value["error"]["action"], expected, "{value}");
        assert_eq!(outcome.exit, exit, "{code}");
        assert_ne!(value["error"]["action"], "retry", "{value}");
    }
}

/// Tokens returned from one Core `match self` source table.
///
/// The Core tables are parsed from their source so a new local error code
/// cannot silently inherit the generic `retry` fallback in `error_action`
/// without this sweep failing. Wire codes are checked against the shared
/// protocol table; local codes must be listed with their deliberate action.
fn core_match_tokens(source: &str, signature: &str) -> Vec<String> {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("missing Core table {signature}"));
    let body = &source[start..];
    let end = body
        .find("\n    }")
        .unwrap_or_else(|| panic!("unterminated Core table {signature}"));
    let body = &body[..end];
    let mut tokens = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find('"') {
        let after = &rest[open + 1..];
        let close = after.find('"').expect("closing quote");
        let token = &after[..close];
        if !token.is_empty()
            && token.chars().all(|character| {
                character.is_ascii_lowercase() || character == '_' || character.is_ascii_digit()
            })
        {
            tokens.push(token.to_owned());
        }
        rest = &after[close + 1..];
    }
    tokens
}

/// Every Core-local code the CLI can project must keep an explicit action.
///
/// Wire codes (those in `proto/v1/error_codes.json`) must match the shared
/// table. Local codes have no wire row, so they are pinned here: `unknown`
/// deliberately uses `refresh` (never resend) and `cancelled` uses `retry`
/// (retry the same command); app-local state codes are terminal input fixes.
const LOCAL_CORE_ERROR_ACTIONS: &[(&str, &str)] = &[
    ("authentication_required", "reauth"),
    ("authorization_expired", "reauth"),
    ("authority_closed", "reauth"),
    ("revoked", "reauth"),
    ("not_paired", "reauth"),
    ("device_quota_exceeded", "manage_devices"),
    ("removal_review_required", "review_in_console"),
    ("host_offline", "retry"),
    ("rejected", "refresh"),
    ("timeout", "retry"),
    ("unknown", "refresh"),
    ("cancelled", "retry"),
    ("channel_mismatch", "retry"),
    ("host_fingerprint_mismatch", "refresh"),
    ("internal_error", "retry"),
    ("other", "retry"),
    ("cache_error", "retry"),
    ("security_error", "retry"),
    ("invalid_configuration", "fix_input"),
    ("stale_catalog", "fix_input"),
    ("not_open", "fix_input"),
    ("unknown_scenario", "fix_input"),
    ("tls_untrusted", "fix_input"),
    ("local_network_denied", "retry"),
    ("server_mismatch", "reauth"),
    ("invitation_expired", "restart_pairing"),
    ("invitation_invalid", "fix_input"),
    ("insecure_downgrade", "fix_input"),
];

#[test]
fn patrol_core_error_tables_have_deliberate_cli_actions() {
    let table: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../proto/v1/error_codes.json"
    )))
    .unwrap();
    let wire_actions: std::collections::BTreeMap<&str, &str> = table["codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap(),
                entry["action"].as_str().unwrap(),
            )
        })
        .collect();

    let app_source = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/core/src/app_state/error.rs"
    ));
    let core_source = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/core/src/api/error.rs"
    ));
    let mut tokens = core_match_tokens(app_source, "    pub fn as_str(self) -> &'static str {");
    tokens.extend(core_match_tokens(
        core_source,
        "    pub fn code(&self) -> &'static str {",
    ));
    tokens.sort();
    tokens.dedup();
    assert!(
        tokens.len() >= 40,
        "parsed too few Core error tokens: {tokens:?}"
    );

    for token in &tokens {
        let expected = match wire_actions.get(token.as_str()) {
            Some(action) => *action,
            None => LOCAL_CORE_ERROR_ACTIONS
                .iter()
                .find(|(code, _)| code == token)
                .unwrap_or_else(|| {
                    panic!(
                        "Core error code `{token}` is neither a wire code nor listed with a deliberate CLI action; add it to error_action and LOCAL_CORE_ERROR_ACTIONS"
                    )
                })
                .1,
        };
        assert_eq!(
            error_action(token),
            expected,
            "CLI action for Core code `{token}`"
        );
        if let Some(info) = whalerein_core::api::classify_error_code(token) {
            assert_eq!(info.name, token.as_str(), "wire name for `{token}`");
            assert_eq!(
                info.action, expected,
                "Core classification for wire code `{token}`"
            );
        }
    }
    for local in [
        "not_open",
        "stale_catalog",
        "unknown_scenario",
        "unknown",
        "timeout",
        "cancelled",
    ] {
        assert!(
            tokens.contains(&local.to_owned()),
            "fixture missing {local}"
        );
    }
}

// ---------------------------------------------------------------------------
// BP-088: history/download recovery commands use the resolved target.
// ---------------------------------------------------------------------------

#[test]
fn patrol_history_and_download_guidance_use_the_resolved_target() {
    use whalerein_core::CoreError;

    let target = SessionKey::new("host-2", "session-1").unwrap();
    let stale = || CoreError::Api {
        code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
        message: "projection changed".into(),
    };

    // Continuation restart, online traversal.
    let history = command(&[
        "session",
        "history",
        "abc",
        "--continuation",
        "stale",
        "--host",
        "host-2",
    ]);
    let outcome = core_error_outcome_for(&history, stale(), Some(&target));
    assert_eq!(outcome.exit, 8);
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains(
            "whalerein session history session-1 --host host-2` (without --continuation)"
        ),
        "{message}"
    );
    assert!(!message.contains("history abc"), "{message}");

    // Continuation restart, cache traversal.
    let cached = command(&[
        "session",
        "history",
        "abc",
        "--cache",
        "--continuation",
        "stale",
        "--host",
        "host-2",
    ]);
    let outcome = core_error_outcome_for(&cached, stale(), Some(&target));
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains(
            "whalerein session history session-1 --host host-2 --cache` (without --continuation)"
        ),
        "{message}"
    );
    assert!(!message.contains("history abc"), "{message}");

    // Stale committed-message reference.
    let exact = command(&[
        "session",
        "history",
        "abc",
        "--message",
        "stale-ref",
        "--host",
        "host-2",
    ]);
    let outcome = core_error_outcome_for(&exact, stale(), Some(&target));
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains(
            "refresh history with `whalerein session history session-1 --host host-2` and retry the exact read"
        ),
        "{message}"
    );
    assert!(!message.contains("history abc"), "{message}");

    // Generic snapshot restart (no continuation or message).
    let page = command(&["session", "history", "abc", "--host", "host-2"]);
    let outcome = core_error_outcome_for(&page, stale(), Some(&target));
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains(
            "re-run `whalerein session history session-1 --host host-2` to start a new traversal"
        ),
        "{message}"
    );
    assert!(!message.contains("history abc"), "{message}");

    // Download guidance points at the resolved Host/session history row.
    for error in [
        CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::UnsupportedCapability),
            message: "attachments unsupported".into(),
        },
        CoreError::NotFound("attachment gone".into()),
    ] {
        let download = command(&[
            "session",
            "download",
            "abc",
            "attachment-1",
            "--to",
            "downloads",
            "--host",
            "host-2",
        ]);
        let outcome = core_error_outcome_for(&download, error, Some(&target));
        let message = outcome.error.unwrap().message;
        assert!(
            message.contains("`whalerein session history session-1 --host host-2`"),
            "{message}"
        );
        assert!(!message.contains("history abc"), "{message}");
    }

    // Without a resolved target the raw positional contract is preserved.
    let raw = command(&[
        "session",
        "history",
        "abc",
        "--continuation",
        "stale",
        "--host",
        "host-2",
    ]);
    let outcome = core_error_outcome(&raw, stale());
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains("whalerein session history abc` (without --continuation)"),
        "{message}"
    );
    assert!(!message.contains("--host host-2"), "{message}");
}
