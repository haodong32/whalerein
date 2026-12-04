use super::*;
use whalerein_core::api::{ModelChoice, PendingCommand};

fn pending(request: &str, command: &str) -> PendingCommand {
    PendingCommand {
        access_url: "http://127.0.0.1:8080".into(),
        host_fingerprint: "00".repeat(32),
        request_id: request.into(),
        command_id: command.into(),
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        status: whalerein_core::api::OnlineStatus::HostAccepted,
    }
}

#[test]
fn question_phase_validation_is_an_input_error_not_stale_data() {
    assert!(validate_requested_question_phase("QUESTION_OPEN").is_ok());
    assert!(validate_requested_question_phase("QUESTION_CONTINUED").is_ok());
    for invalid in ["question_open", "OPEN", "", "QUESTION_OPEN "] {
        let error = validate_requested_question_phase(invalid).unwrap_err();
        assert_eq!(error.code(), "invalid_argument");
        assert_eq!(error.exit_code(), 2);
    }
    let unanswerable = validate_requested_question_phase("QUESTION_REPLY_QUEUED").unwrap_err();
    assert_eq!(unanswerable.code(), "invalid_argument");
    assert!(unanswerable.to_string().contains("not answerable"));
    assert!(validate_source_question_phase("QUESTION_CONTINUED").is_ok());
    let current = validate_source_question_phase("QUESTION_SETTLED").unwrap_err();
    assert_eq!(current.code(), "invalid_argument");
    assert!(current.to_string().contains("current question phase"));
}

#[test]
fn question_cancel_guidance_points_at_a_real_pending_request() {
    let commands = vec![pending("request-1", "command-1")];
    let matched = question_cancel_message("command-1", &commands);
    assert!(matched.contains("operation recover request-1"), "{matched}");
    let typo = question_cancel_message("command-typо", &commands);
    assert!(typo.contains("No pending command matches"), "{typo}");
    assert!(
        typo.contains("Pending commands: command-1 (request request-1)"),
        "{typo}"
    );
    let empty = question_cancel_message("command-typо", &[]);
    assert!(empty.contains("operation list"), "{empty}");
    assert!(!empty.contains("Pending commands:"), "{empty}");
}

#[test]
fn model_selection_match_requires_the_exact_effective_choice() {
    let current = SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: false,
        next: Some(ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: Some("high".into()),
        }),
        pending_known: true,
    };
    assert!(model_selection_matches(
        &current,
        "provider",
        "model",
        Some("high")
    ));
    assert!(!model_selection_matches(
        &current, "provider", "model", None
    ));
    assert!(!model_selection_matches(
        &current,
        "provider",
        "other",
        Some("high")
    ));
    assert!(!model_selection_matches(
        &current,
        "other",
        "model",
        Some("high")
    ));
    let empty = SessionModel {
        next: None,
        ..current.clone()
    };
    assert!(!model_selection_matches(
        &empty,
        "provider",
        "model",
        Some("high")
    ));
}
