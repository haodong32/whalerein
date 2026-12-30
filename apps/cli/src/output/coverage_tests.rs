//! Coverage for the failure guidance and edge renderers.
//
// Every case here is a documented contract: which next step a failure names,
// how a partly observed Host status is labelled, and which lifecycle fields a
// machine or human reader must see.

use super::*;
use clap::Parser;
use whalerein_core::api::{AccountHost, OnlineStatus, SessionCapabilities};

fn command(args: &[&str]) -> Command {
    crate::cli::Cli::try_parse_from(std::iter::once("whalerein").chain(args.iter().copied()))
        .expect("fixture arguments parse")
        .into_command()
        .0
}

fn guidance(command: &Command, error: whalerein_core::CoreError) -> CliOutcome {
    core_error_outcome(command, error)
}

#[test]
fn cloud_reauthorization_and_host_identity_failures_name_their_next_step() {
    use whalerein_core::CoreError;

    let expired = guidance(&command(&["status"]), CoreError::AuthenticationRequired);
    assert_eq!(
        expired.to_json()["error"]["code"],
        "authentication_required"
    );
    assert!(expired
        .render()
        .contains("Cloud sign-in must be refreshed. Run `whalerein login`."));

    let authorization = guidance(&command(&["status"]), CoreError::AuthorizationExpired);
    assert_eq!(
        authorization.to_json()["error"]["code"],
        "authorization_expired"
    );
    assert!(
        authorization
            .render()
            .contains("recover the original operation"),
        "{}",
        authorization.human
    );

    let hosts = guidance(&command(&["host", "list"]), CoreError::Unauthorized);
    assert!(hosts
        .render()
        .contains("Cloud authorization is required. Run `whalerein login`"));

    let unpaired = guidance(&command(&["session", "list"]), CoreError::NotPaired);
    assert!(unpaired.render().contains("host connect --invite-stdin"));

    let fingerprint = guidance(
        &command(&["host", "connect", "host-1"]),
        CoreError::FingerprintMismatch {
            expected: "aa".into(),
            actual: "bb".into(),
        },
    );
    let text = fingerprint.render();
    assert_eq!(
        fingerprint.to_json()["error"]["code"],
        "host_fingerprint_mismatch"
    );
    assert!(text.contains("verify the Host fingerprint out of band"));
    assert!(text.contains("Do not re-pair against an unverified fingerprint"));
}

#[test]
fn capability_and_selection_failures_distinguish_retryable_from_terminal() {
    use whalerein_core::CoreError;

    let send = guidance(
        &command(&["session", "send", "session-1", "hello"]),
        CoreError::Unsupported,
    );
    assert!(send
        .render()
        .contains("the selected delivery mode is unavailable on this Host"));
    let other = guidance(
        &command(&["session", "wait", "session-1"]),
        CoreError::Unsupported,
    );
    assert!(other
        .render()
        .contains("upgrade the Host plugin or use a supported command"));

    let selection = guidance(
        &command(&["session", "list"]),
        CoreError::SelectionRequired {
            candidates: "a, b".into(),
        },
    );
    assert!(selection
        .render()
        .contains("several Agents are eligible. Run `whalerein agent list"));
    let unavailable = guidance(
        &command(&["session", "list"]),
        CoreError::InstanceUnavailable {
            instance_id: "agent-1".into(),
        },
    );
    assert!(unavailable
        .render()
        .contains("the selected Agent is unknown, unchecked, offline or stale"));

    let digest = guidance(
        &command(&[
            "session",
            "approval",
            "approve",
            "a-1",
            "--digest",
            &"01".repeat(32),
            "--version",
            "1",
        ]),
        CoreError::ApprovalDigestMismatch,
    );
    assert!(digest
        .render()
        .contains("the approval changed or the digest is not the public routed digest"));

    let protocol = guidance(&command(&["status"]), CoreError::ProtocolIncompatible);
    assert!(protocol
        .render()
        .contains("upgrade WhaleRein so the CLI, Host plugin, and Access share"));
    let security = guidance(
        &command(&["status"]),
        CoreError::Security("host identity changed".into()),
    );
    assert!(security
        .render()
        .contains("revoke this device and pair again"));
}

#[test]
fn a_stale_approval_decision_points_at_the_refreshed_value() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    // After #185 an approval decision is submitted in one round trip and the
    // Host enforces the review guard. A changed version or digest comes back
    // as `approval_version_mismatch` (Hub's `approval_guard_mismatch`), never
    // as the `payload_digest_mismatch` the old client-side preflight produced.
    let stale = guidance(
        &command(&[
            "session",
            "approval",
            "approve",
            "a-1",
            "--digest",
            &"01".repeat(32),
            "--version",
            "1",
        ]),
        CoreError::Host {
            code: Some(ErrorCode::ApprovalVersionMismatch),
            message: "approval_guard_mismatch".into(),
        },
    );
    let text = stale.render();
    assert_eq!(
        stale.to_json()["error"]["code"],
        "approval_version_mismatch",
        "{text}"
    );
    assert_eq!(stale.to_json()["error"]["action"], "refresh", "{text}");
    assert!(
        text.contains(
            "Re-read it with `whalerein session approval list <session-id>` and decide again"
        ),
        "{text}"
    );
}

#[test]
fn expired_resolved_and_unavailable_approval_decisions_name_the_refresh() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    // The Host guard refuses an expired, already-resolved or unavailable
    // approval with the dedicated wire codes (`dispatch.rs` deny_error and the
    // admission refusal), never by forwarding the decision to the Source.
    // Each refusal has a different action contract, so the CLI must not fall
    // back to a raw Host error that hides the refresh/retry step.
    for action in ["approve", "reject"] {
        for (code, expected_action, needle) in [
            (ErrorCode::ApprovalExpired, "refresh", "expired"),
            (
                ErrorCode::ApprovalAlreadyResolved,
                "refresh",
                "already resolved elsewhere",
            ),
            (
                ErrorCode::ApprovalUnavailable,
                "retry",
                "cannot be resolved right now",
            ),
        ] {
            let outcome = guidance(
                &command(&[
                    "session",
                    "approval",
                    action,
                    "a-1",
                    "--digest",
                    &"01".repeat(32),
                    "--version",
                    "1",
                ]),
                CoreError::Host {
                    code: Some(code),
                    message: "rejected".into(),
                },
            );
            let value = outcome.to_json();
            assert_eq!(
                value["error"]["code"],
                code.as_str_name(),
                "{action}: {value}"
            );
            assert_eq!(
                value["error"]["action"], expected_action,
                "{action} {code:?}: {value}"
            );
            let text = outcome.render();
            assert!(
                text.contains("whalerein session approval list <session-id>"),
                "{action} {code:?}: {text}"
            );
            assert!(text.contains(needle), "{action} {code:?}: {text}");
            // None of these refusals may invite a blind resend of the decision.
            assert!(!text.contains("decide again from the refreshed value"));
            assert_eq!(outcome.exit, 8, "{action} {code:?}");
        }
    }
}

#[test]
fn refused_question_answers_point_at_a_refreshed_batch() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    // An interactive answer prompt can outlive the reviewed batch. The Host
    // then refuses the submission with `conflict` (already answered or changed),
    // `expired`, or `not_found`; the answer was never applied. The CLI must name
    // the fresh question list instead of leaving the Host refusal raw.
    for (code, expected_action, exit, needle) in [
        (ErrorCode::Conflict, "refresh", 8, "already answered"),
        (ErrorCode::Expired, "retry", 7, "expired"),
        (ErrorCode::NotFound, "refresh", 3, "no longer available"),
    ] {
        let outcome = guidance(
            &command(&[
                "session",
                "question",
                "answer",
                "session-1",
                "batch-1",
                "--input",
                "answers.json",
            ]),
            CoreError::Host {
                code: Some(code),
                message: "rejected".into(),
            },
        );
        let value = outcome.to_json();
        assert_eq!(value["error"]["code"], code.as_str_name(), "{value}");
        assert_eq!(
            value["error"]["action"], expected_action,
            "{code:?}: {value}"
        );
        assert_eq!(outcome.exit, exit, "{code:?}");
        let text = outcome.render();
        assert!(
            text.contains("whalerein session question list <session-id>"),
            "{code:?}: {text}"
        );
        assert!(text.contains(needle), "{code:?}: {text}");
    }
}

#[test]
fn local_question_answer_conflicts_keep_their_own_recovery() {
    use whalerein_core::CoreError;

    // A wrong or foreign `--command-id` is a local conflict with its own fix;
    // it must not be rewritten as a stale question batch with a list command.
    let outcome = guidance(
        &command(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--input",
            "answers.json",
            "--command-id",
            "command-1",
        ]),
        CoreError::Conflict("recovered command is not a question answer".into()),
    );
    let text = outcome.render();
    assert!(
        text.contains("recovered command is not a question answer"),
        "{text}"
    );
    assert!(
        !text.contains("whalerein session question list <session-id>"),
        "{text}"
    );
}

#[test]
fn pairing_refusals_name_the_fresh_invitation_or_retained_evidence() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    let invite = command(&["host", "connect", "--invite-stdin"]);
    let cloud = command(&["host", "connect"]);
    let api = |code: ErrorCode, message: &str| CoreError::Api {
        code: Some(code),
        message: message.into(),
    };

    // Standalone claim statuses: the owner rejected the request or the
    // one-time invitation expired while waiting for approval.
    let rejected = guidance(
        &invite,
        api(
            ErrorCode::ApprovalRejected,
            "the Host owner rejected the pairing request",
        ),
    );
    assert_eq!(rejected.to_json()["error"]["code"], "approval_rejected");
    assert_eq!(rejected.to_json()["error"]["action"], "restart_pairing");
    assert_eq!(rejected.exit, 4);
    let text = rejected.render();
    assert!(text.contains("fresh invitation"), "{text}");
    assert!(text.contains("host connect --invite-stdin"), "{text}");

    let expired = guidance(
        &invite,
        api(ErrorCode::Expired, "the pairing request expired"),
    );
    assert_eq!(expired.to_json()["error"]["code"], "expired");
    assert_eq!(expired.to_json()["error"]["action"], "retry");
    assert_eq!(expired.exit, 7);
    let text = expired.render();
    assert!(text.contains("fresh invitation"), "{text}");
    assert!(text.contains("host connect --invite-stdin"), "{text}");

    // An unfinished or committed-but-unavailable pairing intent needs a new
    // confirmed pairing; Cloud does not have an invitation to reuse.
    let fenced = guidance(&cloud, CoreError::PairingFenced);
    assert_eq!(fenced.to_json()["error"]["action"], "restart_pairing");
    assert_eq!(fenced.exit, 8);
    let text = fenced.render();
    assert!(text.contains("fresh invitation"), "{text}");
    assert!(text.contains("whalerein host connect` again"), "{text}");

    let unavailable = guidance(&cloud, CoreError::PairingCommittedUnavailable);
    assert_eq!(unavailable.to_json()["error"]["action"], "restart_pairing");
    assert_eq!(unavailable.exit, 8);
    let text = unavailable.render();
    assert!(text.contains("operation list"), "{text}");
    assert!(text.contains("fresh invitation"), "{text}");

    let unconfirmed = guidance(&cloud, CoreError::PairingCommittedUnconfirmed);
    assert_eq!(unconfirmed.to_json()["error"]["action"], "review_pairing");
    assert_eq!(unconfirmed.exit, 8);
    let text = unconfirmed.render();
    assert!(text.contains("operation list"), "{text}");
    assert!(text.contains("do not pair again blindly"), "{text}");

    // A standalone invitation that is already expired or unusable restarts
    // pairing; neither code permits reuse of that invitation.
    for (error, code, action, exit) in [
        (
            CoreError::InvitationExpired,
            "invitation_expired",
            "restart_pairing",
            7,
        ),
        (
            CoreError::InvitationInvalid,
            "invitation_invalid",
            "fix_input",
            2,
        ),
    ] {
        let outcome = guidance(&invite, error);
        assert_eq!(outcome.to_json()["error"]["code"], code);
        assert_eq!(outcome.to_json()["error"]["action"], action);
        assert_eq!(outcome.exit, exit);
        let text = outcome.render();
        assert!(text.contains("fresh invitation"), "{code}: {text}");
        assert!(
            text.contains("host connect --invite-stdin"),
            "{code}: {text}"
        );
    }
}

#[test]
fn model_set_failures_explain_what_was_persisted() {
    use whalerein_core::CoreError;

    let rejected = guidance(
        &command(&[
            "session",
            "model",
            "set",
            "session-1",
            "--provider",
            "p",
            "--model",
            "m",
        ]),
        CoreError::InvalidInput("rejected".into()),
    );
    assert!(rejected
        .render()
        .contains("the Host rejected this provider/model and no change was made"));

    let offline = guidance(
        &command(&[
            "session",
            "model",
            "set",
            "session-1",
            "--provider",
            "p",
            "--model",
            "m",
        ]),
        CoreError::Unavailable("transport".into()),
    );
    assert!(offline.render().contains("no change is confirmed"));

    let missing = guidance(
        &command(&[
            "session",
            "model",
            "set",
            "session-1",
            "--provider",
            "p",
            "--model",
            "m",
        ]),
        CoreError::NotFound("session".into()),
    );
    assert!(missing.render().contains("nothing changed"));

    let unknown = guidance(
        &command(&["session", "model", "get", "session-1"]),
        CoreError::UnknownResult,
    );
    assert!(unknown
        .render()
        .contains("the selection may or may not have been applied"));
}

#[test]
fn history_and_question_pagination_failures_restart_the_right_traversal() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    let snapshot = || CoreError::Source {
        code: Some(ErrorCode::SnapshotRequired),
        message: "projection changed".into(),
    };

    let cached = guidance(
        &command(&[
            "session",
            "history",
            "session-1",
            "--cache",
            "--continuation",
            "token",
        ]),
        snapshot(),
    );
    assert!(cached
        .render()
        .contains("restart traversal with `whalerein session history session-1 --cache`"));

    let remote = guidance(
        &command(&["session", "history", "session-1", "--continuation", "token"]),
        snapshot(),
    );
    let remote_text = remote.render();
    assert!(remote_text.contains("restart traversal with `whalerein session history session-1`"));
    assert!(!remote_text.contains("--cache"));

    let exact = guidance(
        &command(&[
            "session",
            "history",
            "session-1",
            "--message",
            "message-token",
        ]),
        CoreError::NotFound("message".into()),
    );
    assert!(exact
        .render()
        .contains("the committed message reference is stale or unavailable"));

    let restart = guidance(&command(&["session", "history", "session-1"]), snapshot());
    assert!(restart
        .render()
        .contains("the content projection changed — re-run"));

    let questions = guidance(
        &command(&["session", "question", "list", "session-1"]),
        snapshot(),
    );
    assert!(questions
        .render()
        .contains("re-run `whalerein session question list <session-id>` without --cursor"));
}

#[test]
fn every_download_failure_states_what_was_preserved() {
    use whalerein_core::CoreError;
    use whalerein_proto::ErrorCode;

    let download = command(&[
        "session",
        "download",
        "session-1",
        "reference",
        "--to",
        "/tmp",
    ]);
    let message = |error: CoreError| guidance(&download, error).render();

    assert!(message(CoreError::ProtocolIncompatible).contains("do not retry this request"));
    let missing = message(CoreError::NotFound("attachment".into()));
    assert!(missing.contains("the attachment occurrence is no longer available"));
    assert!(missing.contains("session history session-1"));
    assert!(
        message(CoreError::Internal("destination not writable".into()))
            .contains("the destination is not writable")
    );
    assert!(message(CoreError::Security("scope".into()))
        .contains("the attachment scope did not match this Host or session"));
    assert!(message(CoreError::Host {
        code: Some(ErrorCode::Internal),
        message: "unexpected".into(),
    })
    .contains("no completed file was saved and temporary data was removed"));
}

fn notice_message(
    category: NoticeCategory,
    state: NoticeState,
    summary: Option<&str>,
) -> ConversationMessage {
    use content_block::{Content, NoticeContent};
    ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![whalerein_core::conversation::ContentBlock {
            block_id: "b-1".into(),
            content: Some(Content::Notice(NoticeContent {
                category,
                state,
                summary: summary.map(str::to_owned),
            })),
        }],
        ..Default::default()
    }
}

#[test]
fn notice_labels_cover_every_category_and_state() {
    for (category, label) in [
        (NoticeCategory::Unspecified, "unspecified"),
        (NoticeCategory::Retry, "retry"),
        (NoticeCategory::MaxOutput, "max-output"),
        (NoticeCategory::Compaction, "compaction"),
        (NoticeCategory::Command, "command"),
        (NoticeCategory::Context, "context"),
        (NoticeCategory::Omission, "omission"),
        (NoticeCategory::UnsupportedContent, "unsupported-content"),
        (NoticeCategory::Turn, "turn"),
    ] {
        let text = render_committed_blocks(
            &notice_message(category, NoticeState::Started, Some("bounded")),
            false,
        );
        assert_eq!(text, format!("[notice {label}/started] bounded"));
    }
    for (state, label) in [
        (NoticeState::Unspecified, "unspecified"),
        (NoticeState::Scheduled, "scheduled"),
        (NoticeState::Started, "started"),
        (NoticeState::Cancelled, "cancelled"),
        (NoticeState::Completed, "completed"),
        (NoticeState::Failed, "failed"),
        (NoticeState::Reached, "reached"),
    ] {
        let text =
            render_committed_blocks(&notice_message(NoticeCategory::Retry, state, None), false);
        assert_eq!(text, format!("[notice retry/{label}]"));
    }
}

#[test]
fn attachment_lines_include_known_intrinsic_pixel_size() {
    use content_block::AttachmentContent;
    let attachment = AttachmentContent {
        media_type: "image/png".to_owned(),
        name: "run.png".to_owned(),
        size: 81,
        available: true,
        attachment_ref: "ref-pixels".to_owned(),
        cache_key: "cache-pixels".to_owned(),
        width: 1200,
        height: 800,
    };
    assert_eq!(
        render_attachment(&attachment),
        "[attachment run.png (image/png, 81 bytes, 1200x800)]"
    );
    let unknown = AttachmentContent {
        width: 0,
        height: 0,
        ..attachment
    };
    assert_eq!(
        render_attachment(&unknown),
        "[attachment run.png (image/png, 81 bytes)]",
        "unknown dimensions must not print a zero size"
    );
}

#[test]
fn tool_activity_renders_call_gaps_progress_failures_and_attachment_results() {
    use content_block::{AttachmentContent, Content};
    use whalerein_core::conversation::{
        ToolActivity, ToolActivityId, ToolOutcome, ToolResultPart, ToolState,
    };

    let mut activity = ToolActivity {
        id: ToolActivityId {
            call_id: "call-1".into(),
        },
        name: "Read".into(),
        summary: Some("Sources/App.swift".into()),
        order: 1,
        state: ToolState::Failed,
        stages: vec![],
        progress: Some("halfway".into()),
        failure_code: Some("permission_denied".into()),
        result: vec![
            ToolResultPart::Text(String::new()),
            ToolResultPart::Attachment(AttachmentContent {
                media_type: "image/png".into(),
                name: "diagram.png".into(),
                size: 12,
                available: false,
                attachment_ref: "ref-1".into(),
                cache_key: String::new(),
                width: 0,
                height: 0,
            }),
        ],
        outcome: ToolOutcome::Failed,
        attempt: None,
        call_missing: true,
        questions: Vec::new(),
    };
    let message = ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![whalerein_core::conversation::ContentBlock {
            block_id: "b-1".into(),
            content: Some(Content::ToolActivity(activity.clone())),
        }],
        ..Default::default()
    };
    let text = render_committed_blocks(&message, false);
    assert!(
        text.contains("(call record outside the read window)"),
        "{text}"
    );
    assert!(text.contains("[tool progress] halfway"), "{text}");
    assert!(text.contains("[tool failure] permission_denied"), "{text}");
    assert!(text.contains("[attachment diagram.png (image/png, 12 bytes, unavailable)]"));
    assert!(!text.contains("[tool result]"));

    // The same activity keeps its typed shape in the JSON projection.
    activity.result = vec![
        ToolResultPart::Text("visible".into()),
        ToolResultPart::Attachment(AttachmentContent {
            media_type: "image/png".into(),
            name: "diagram.png".into(),
            size: 12,
            available: true,
            attachment_ref: "ref-1".into(),
            cache_key: String::new(),
            width: 0,
            height: 0,
        }),
    ];
    let mut message = message;
    message.blocks[0].content = Some(Content::ToolActivity(activity));
    let value = tail_event_json(
        &ViewUpdate::Message {
            message,
            origin: None,
            preview_prefix: None,
        },
        false,
    )
    .unwrap();
    let block = &value["data"]["event"]["blocks"][0];
    assert_eq!(block["type"], "tool_activity");
    assert_eq!(
        block["result"][0],
        json!({"type": "text", "text": "visible"})
    );
    assert_eq!(block["result"][1]["name"], "diagram.png");
    assert_eq!(block["result"][1]["available"], true);
    assert_eq!(block["state"], "failed");
}

#[test]
fn empty_block_content_is_skipped_instead_of_rendered_as_a_blank_line() {
    let message = ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![
            whalerein_core::conversation::ContentBlock {
                block_id: "empty".into(),
                content: None,
            },
            whalerein_core::conversation::ContentBlock {
                block_id: "text".into(),
                content: Some(content_block::Content::Text(content_block::TextContent {
                    text: "kept".into(),
                })),
            },
        ],
        ..Default::default()
    };
    assert_eq!(render_committed_blocks(&message, false), "kept");
}

fn account_host(
    observation: &str,
    enrollment_state: &str,
    presence: &str,
    enrolled: bool,
    online: bool,
) -> AccountHost {
    AccountHost {
        host_id: "host-1".into(),
        display_name: "Studio".into(),
        online,
        enrolled,
        presence: presence.into(),
        observation: observation.into(),
        enrollment_state: enrollment_state.into(),
        device_access: "ready".into(),
        pairing_eligible: true,
        route: None,
        agent_count: 1,
        connected_clients: 2,
        summary_observed_at_unix_ms: 1,
        summary_stale: false,
    }
}

#[test]
fn directory_status_separates_presence_from_device_access() {
    assert_eq!(
        directory_status(&account_host("missing", "unknown", "offline", false, false)),
        "not enrolled"
    );
    assert_eq!(
        directory_status(&account_host(
            "known",
            "enrollment_pending",
            "offline",
            false,
            false
        )),
        "enrollment pending"
    );
    assert_eq!(
        directory_status(&account_host(
            "known",
            "enrollment_disabled",
            "offline",
            false,
            false
        )),
        "disabled"
    );
    assert_eq!(
        directory_status(&account_host(
            "known",
            "enrolled",
            "unavailable",
            true,
            false
        )),
        "status unavailable"
    );
    assert_eq!(
        directory_status(&account_host("known", "enrolled", "online", true, true)),
        "online"
    );
    assert_eq!(
        directory_status(&account_host("known", "enrolled", "offline", true, false)),
        "offline"
    );
    assert_eq!(
        directory_status(&account_host("other", "enrolled", "online", true, true)),
        "status unavailable"
    );
}

#[test]
fn a_never_observed_host_connection_is_unknown_not_stale() {
    let empty: HostConnectionObservation = (None, None);
    assert_eq!(
        host_connection_data(&empty),
        json!({
            "state": "unknown",
            "code": null,
            "since_unix_ms": null,
            "observed": "unknown",
        })
    );
    assert_eq!(render_host_connection(&empty), "unknown");

    let probe_only: HostConnectionObservation = (None, Some("host_offline"));
    assert_eq!(host_connection_data(&probe_only)["state"], "unavailable");
    assert_eq!(
        render_host_connection(&probe_only),
        "unavailable (host_offline)"
    );
}

#[test]
fn relative_time_labels_the_future_and_every_past_bucket() {
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    assert_eq!(relative_time(0), "unknown");
    assert_eq!(relative_time(-1), "unknown");
    assert_eq!(relative_time(now_ms - 5_000), "just now");
    assert_eq!(relative_time(now_ms - 120_000), "2m ago");
    assert_eq!(relative_time(now_ms - 7_200_000), "2h ago");
    assert_eq!(relative_time(now_ms - 172_800_000), "2d ago");
    assert!(relative_time(now_ms + 172_800_000).starts_with("in 2d"));
    assert!(relative_time(now_ms + 120_000).starts_with("in 2m"));
}

#[test]
fn every_lifecycle_receipt_field_reaches_the_human_receipt() {
    use whalerein_core::api::LifecycleReceipt;

    let handle = CommandHandle {
        request_id: "r-1".into(),
        command_id: "c-1".into(),
        status: OnlineStatus::Succeeded,
        model_selection: None,
        message_id: None,
        delivery_id: None,
        lifecycle_receipt: Some(LifecycleReceipt {
            session_id: "session-1".into(),
            parent_session_id: Some("session-0".into()),
            operation: "fork".into(),
            disposition: "READY_WITH_WARNING".into(),
            warning_code: Some("workspace_attach_failed".into()),
            operation_id: Some("op-1".into()),
            phase: Some("NATIVE".into()),
            reason_code: Some("NATIVE_WORKSPACE_UNAVAILABLE".into()),
            retryable: true,
            reconcile_mode: Some("OPERATION_ID".into()),
            reconcile_key: Some("op-1".into()),
            warning_detail: None,
            session: None,
        }),
        question_receipt: None,
    };
    let text = render_command(&handle);
    for expected in [
        "parent: session-0",
        "phase: NATIVE",
        "warning: workspace_attach_failed",
        "reason: NATIVE_WORKSPACE_UNAVAILABLE",
        "retryable: yes",
        "operation id: op-1",
        "reconcile: OPERATION_ID op-1",
    ] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }

    let completed = render_lifecycle_outcome(&CommandHandle {
        lifecycle_receipt: Some(LifecycleReceipt {
            session_id: String::new(),
            parent_session_id: None,
            operation: "fork".into(),
            disposition: "READY".into(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        }),
        ..handle.clone()
    })
    .unwrap();
    assert_eq!(completed, "Operation completed.\n");

    let unknown = render_lifecycle_outcome(&CommandHandle {
        lifecycle_receipt: Some(LifecycleReceipt {
            session_id: String::new(),
            parent_session_id: None,
            operation: "fork".into(),
            disposition: "UNKNOWN".into(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        }),
        ..handle.clone()
    })
    .unwrap();
    assert!(unknown.contains("Outcome unknown"));
    assert!(!unknown.contains("operation id:"));
    assert!(!unknown.contains("reconcile:"));

    let mut unsupported = handle.clone();
    unsupported.lifecycle_receipt.as_mut().unwrap().disposition = "OTHER".into();
    assert!(render_lifecycle_outcome(&unsupported).is_none());
}

#[test]
fn download_outcome_reports_whether_integrity_was_verified() {
    let outcome = DownloadOutcome {
        path: std::path::PathBuf::from("/tmp/file.bin"),
        bytes: 12,
        name: "file.bin".into(),
        media_type: "application/octet-stream".into(),
        sha256: "ab".repeat(32),
        verified: false,
    };
    let text = render_download(&outcome);
    assert!(text.contains("Saved: /tmp/file.bin"), "{text}");
    assert!(text.contains("Verified: no"), "{text}");
    assert_eq!(
        download_data(
            &SessionKey::new("host-1", "session-1").unwrap(),
            "ref",
            &outcome
        )["verified"],
        false
    );
}

fn session_summary(
    title: &str,
    instance: &str,
    archived: bool,
) -> whalerein_core::api::SessionSummary {
    whalerein_core::api::SessionSummary {
        session_id: "session-1".into(),
        title: title.into(),
        cwd: "/work".into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms: 2,
        running: true,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: String::new(),
        history_cursor: String::new(),
        source_capabilities: None,
        queued_prompts: 0,
        archived,
        instance_id: instance.into(),
        needs_confirmation: false,
    }
}

fn source_instance(
    agent_id: &str,
    name: &str,
    capabilities: SessionCapabilities,
) -> whalerein_core::api::SourceInstance {
    whalerein_core::api::SourceInstance {
        agent_id: agent_id.into(),
        product: "codex".into(),
        name: name.into(),
        profile: "default".into(),
        status: "online".into(),
        conflict: false,
        sessions: 2,
        clients: 1,
        last_seen_unix_ms: 6,
        current_instance_id: None,
        availability: whalerein_core::api::SourceAvailability::Online,
        capabilities,
        checked: true,
        store_scope: "shared".into(),
    }
}

#[test]
fn an_empty_agent_catalog_states_the_absence_instead_of_a_header() {
    assert_eq!(
        render_agents("host-1", &[]),
        "No Agents are shared with this device.\n"
    );
    let bare = source_instance("agent-1", "Agent", SessionCapabilities::default());
    assert!(render_agents("host-1", std::slice::from_ref(&bare))
        .contains("Agent\tcodex\tonline\t2\t1\tagent-1"));
    assert!(render_agent("host-1", &bare).contains("Capabilities none"));
    assert!(render_agent("host-1", &bare).contains("Current incarnation –"));
}

#[test]
fn session_rows_name_untitled_sessions_and_prefer_a_catalog_display_name() {
    let catalog = whalerein_core::api::SourceCatalog {
        visibility_generation: 1,
        instances: vec![source_instance(
            "agent-1",
            "Named Agent",
            SessionCapabilities::default(),
        )],
        routing_version: 1,
    };
    let list = whalerein_core::api::SessionList {
        sessions: vec![
            session_summary("   ", "agent-1", false),
            session_summary("kept", "missing-agent", false),
        ],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: vec![],
    };
    let text = render_sessions(&list, 2, Some(&catalog));
    assert!(text.contains("Untitled\tNamed Agent\trunning"), "{text}");
    assert!(text.contains("kept\tmissing-agent\trunning"), "{text}");
    assert!(render_sessions(&list, 9, Some(&catalog)).contains("Showing 2 of 9."));

    let mut incomplete = list.clone();
    incomplete.complete = false;
    assert!(render_sessions(&incomplete, 2, None)
        .starts_with("Some Agents could not refresh. The list may be incomplete.\n"));
    incomplete.source = "cache".into();
    assert!(render_sessions(&incomplete, 2, None)
        .starts_with("Showing saved sessions. The Host could not refresh this list.\n"));
    assert!(
        render_session_details(&session_summary("kept", "agent-1", false), true, None)
            .contains("(last known)\nSource: local cache")
    );
}

#[test]
fn model_selection_rendering_names_effort_and_provenance() {
    let choice = Some(whalerein_core::api::ModelChoice {
        provider: "provider".into(),
        model: "model".into(),
        effort: Some("high".into()),
    });
    assert_eq!(
        render_model_choice("next", &choice),
        "next: provider model effort=high\n"
    );
    assert_eq!(render_model_choice("next", &None), "next: (none)\n");

    let model = whalerein_core::api::SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: true,
        next: None,
        pending_known: false,
    };
    let text = render_session_model(&model);
    assert!(text.contains("The source default is a fallback, not a recorded choice."));
    assert!(text.contains("A pending selection cannot be proven for this session."));
    assert!(text.contains("Select one with `whalerein session model set"));

    let settled = whalerein_core::api::SessionModel {
        pending: Some(choice.clone().unwrap()),
        last_used: Some(choice.clone().unwrap()),
        default_selection: None,
        default_is_fallback: false,
        next: Some(choice.clone().unwrap()),
        pending_known: true,
    };
    let text = render_session_model(&settled);
    assert!(text.contains("pending: provider model effort=high"));
    assert!(!text.contains("cannot be proven"));
}

#[test]
fn question_pages_render_cursors_unavailable_content_and_multiple_choice() {
    use whalerein_core::api::{
        QuestionBatchInfo, QuestionItemInfo, QuestionOptionInfo, QuestionPageInfo,
    };

    let empty = QuestionPageInfo {
        batches: vec![],
        next_cursor: "cursor-1".into(),
        stamp: None,
        complete: false,
        encoded_bytes: 0,
    };
    let text = render_questions(&empty, "host-1");
    assert!(text.contains("No pending questions."));
    assert!(text.contains("continue with --cursor cursor-1"));

    let item = QuestionItemInfo {
        id: "q-1".into(),
        question: "Which files?".into(),
        detail: Some("Pick carefully".into()),
        header: None,
        options: vec![QuestionOptionInfo {
            label: "Sources".into(),
            description: Some("App sources".into()),
        }],
        multi_select: true,
        intent: None,
    };
    let batch = QuestionBatchInfo {
        session_id: "session-1".into(),
        batch_id: "batch-1".into(),
        source_epoch: "epoch".into(),
        version: 3,
        digest: vec![1; 32],
        phase: "QUESTION_OPEN".into(),
        questions: vec![item],
        answerable: true,
        content_unavailable: true,
    };
    let page = QuestionPageInfo {
        batches: vec![batch.clone()],
        next_cursor: "cursor-2".into(),
        stamp: None,
        complete: false,
        encoded_bytes: 0,
    };
    let text = render_questions(&page, "host-1");
    assert!(text.contains("(choose multiple)"), "{text}");
    assert!(text.contains("Pick carefully"), "{text}");
    assert!(text.contains("Sources — App sources"), "{text}");
    assert!(text.contains("question content is unavailable"), "{text}");
    assert!(!text.contains("Answer: whalerein session question answer"));
    assert!(text.contains("Continue with --cursor cursor-2."));
}

#[test]
fn history_page_and_message_output_list_every_attachment_row() {
    use content_block::{AttachmentContent, Content};
    use whalerein_core::conversation::{
        ToolActivity, ToolActivityId, ToolOutcome, ToolResultPart, ToolState,
    };
    use whalerein_core::history::{HistoryPage, HistorySource};

    let key = SessionKey::new("host-1", "session-1").unwrap();
    let attachment = AttachmentContent {
        media_type: "image/png".into(),
        name: "diagram.png".into(),
        size: 12,
        available: true,
        attachment_ref: "ref-1".into(),
        cache_key: String::new(),
        width: 0,
        height: 0,
    };
    let unavailable = AttachmentContent {
        available: false,
        attachment_ref: String::new(),
        ..attachment.clone()
    };
    let message = ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![whalerein_core::conversation::ContentBlock {
            block_id: "tool".into(),
            content: Some(Content::ToolActivity(ToolActivity {
                id: ToolActivityId {
                    call_id: "call-1".into(),
                },
                name: "Read".into(),
                summary: None,
                order: 1,
                state: ToolState::Succeeded,
                stages: vec![],
                progress: None,
                failure_code: None,
                result: vec![
                    ToolResultPart::Attachment(attachment.clone()),
                    ToolResultPart::Attachment(unavailable.clone()),
                ],
                outcome: ToolOutcome::Succeeded,
                attempt: None,
                call_missing: false,
                questions: Vec::new(),
            })),
        }],
        ..Default::default()
    };
    let page = HistoryPage {
        source: HistorySource::Online,
        projection: "projection-1".into(),
        complete: true,
        messages: vec![message],
        activities: vec![],
        continuation: None,
    };
    let human = render_history_page(&key, &page, false);
    assert!(
        human.contains("Attachment: diagram.png (image/png, 12 bytes)"),
        "{human}"
    );
    assert!(human.contains("unavailable"), "{human}");
    let data = history_page_data(&key, &page, false);
    assert!(data["attachments"][0]["save_command"].is_string());
    assert!(data["attachments"][1]["save_command"].is_null());

    let empty = HistoryPage {
        source: HistorySource::Online,
        projection: "projection-1".into(),
        complete: true,
        messages: vec![],
        activities: vec![],
        continuation: None,
    };
    assert!(
        render_history_page(&key, &empty, false).contains("No committed messages in this page.")
    );

    let hidden = ConversationMessage {
        message_id: "m-2".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks: vec![whalerein_core::conversation::ContentBlock {
            block_id: "r".into(),
            content: Some(Content::Reasoning(content_block::ReasoningContent {
                text: "private".into(),
            })),
        }],
        ..Default::default()
    };
    let page = HistoryPage {
        messages: vec![hidden],
        ..empty
    };
    let human = render_history_page(&key, &page, false);
    assert!(!human.contains("[assistant]"), "{human}");
    assert!(!human.contains("private"), "{human}");
}

fn attempt(view: &str) -> AttemptRef {
    AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: view.into(),
    }
}

#[test]
fn attempt_endings_and_unavailable_sources_have_explicit_labels() {
    let mut renderer = TailRenderer::new(false);
    for (outcome, label) in [
        (AttemptOutcome::Abandoned, "abandoned"),
        (AttemptOutcome::Interrupted, "interrupted"),
        (AttemptOutcome::AttemptFailed, "failed"),
        (AttemptOutcome::Unspecified, "ended"),
    ] {
        let text = renderer.render(&ViewUpdate::AttemptEnded {
            attempt: attempt("a-1"),
            outcome,
        });
        assert_eq!(text, format!("[attempt {label}]\n"));
    }
    let state = whalerein_core::conversation::SessionState {
        run_phase: RunPhase::SourceUnavailable,
        ..Default::default()
    };
    let text = renderer.render(&ViewUpdate::State(state));
    assert_eq!(text, "[state] source-unavailable\n");
}

#[test]
fn a_cli_outcome_without_human_text_falls_back_to_pretty_json() {
    let outcome = CliOutcome {
        command: "session.list".into(),
        data: Some(json!({"sessions": []})),
        error: None,
        human: String::new(),
        exit: 0,
    };
    let text = outcome.render();
    assert!(text.contains("\"sessions\": []"), "{text}");
    assert!(text.ends_with('\n'));
}

#[test]
fn error_action_covers_local_codes_without_a_wire_name() {
    assert_eq!(error_action("invalid_configuration"), "fix_input");
    assert_eq!(error_action("device_quota_exceeded"), "manage_devices");
    assert_eq!(error_action("revoked"), "reauth");
    assert_eq!(error_action("not_paired"), "reauth");
    assert_eq!(error_action("cancelled"), "retry");
    assert_eq!(error_action("unknown"), "refresh");
    // Standalone failure codes keep the Wire action of their counterpart.
    assert_eq!(error_action("tls_untrusted"), "fix_input");
    assert_eq!(error_action("local_network_denied"), "retry");
    assert_eq!(error_action("server_mismatch"), "reauth");
    // Expiry restarts pairing with a fresh invitation; it is not a retryable
    // transport failure and must agree with Core's projection.
    assert_eq!(error_action("invitation_expired"), "restart_pairing");
    assert_eq!(error_action("invitation_invalid"), "fix_input");
    assert_eq!(error_action("insecure_downgrade"), "fix_input");
}

#[test]
fn sanitize_field_drops_whole_escape_sequences_including_unknown_prefixes() {
    assert_eq!(sanitize_field("\u{1b}Xkept"), "kept");
    assert_eq!(sanitize_field("a\u{1b}[31mred\u{1b}[0m"), "ared");
    assert_eq!(sanitize_field("a\u{1b}]0;title\u{7}b"), "ab");
    assert_eq!(sanitize_field("line\tone\nnext"), "line\\tone\\nnext");
}

#[test]
fn sanitize_field_preserves_text_after_st_terminated_osc_hyperlinks() {
    let hyperlink = "\u{1b}]8;;https://example.com\u{1b}\\Click here\u{1b}]8;;\u{1b}\\";
    assert_eq!(sanitize_field(hyperlink), "Click here");
}

#[test]
fn snapshot_preview_and_data_keep_every_captured_section() {
    let snapshot = DiagnosticsSnapshot {
        schema: "whalerein/v1".into(),
        capture_id: "capture-1".into(),
        capture_time_unix_ms: 7,
        bytes: Vec::new(),
        text: serde_json::to_string(&json!({
            "report": {"address": "https://access.test"},
            "core_version": "0.1.0",
            "cache_warning": "stale cache",
            "redactions": ["private keys"],
        }))
        .unwrap(),
        summary: "capture without newline".into(),
        redaction_fields: vec![],
        last_failure_code: None,
        last_failure_layer: None,
        last_failure_stage: None,
        core_version: "0.1.0".into(),
        protocol_version: None,
        address: None,
        fields: Vec::new(),
        hosts: vec![],
    };
    assert_eq!(render_snapshot(&snapshot), "capture without newline\n");
    let data = snapshot_data(&snapshot);
    assert_eq!(data["address"], "https://access.test");
    assert_eq!(data["core_version"], "0.1.0");
    assert_eq!(data["cache_warning"], "stale cache");
    assert_eq!(data["capture_id"], "capture-1");

    let mut invalid = snapshot.clone();
    invalid.text = "not json".into();
    assert_eq!(
        snapshot_data(&invalid),
        json!({
            "capture_id": "capture-1",
            "captured_at_unix_ms": 7,
        })
    );
}

#[test]
fn relative_time_bounds_the_future_seconds_bucket() {
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    assert_eq!(relative_time(-5_000), "unknown");
    assert_eq!(relative_time(now_ms + 5_000), "in 5s");
}

#[test]
fn cloud_host_rows_label_every_device_access_state() {
    let mut host = account_host("known", "enrolled", "online", true, true);
    for (access, label) in [
        ("ready", "paired"),
        ("absent", "needs pairing"),
        ("pending", "pairing pending"),
        ("revocation_pending", "revocation pending"),
        ("revoked", "revoked"),
        ("other", "unavailable"),
    ] {
        host.device_access = access.into();
        let text = render_account_hosts(std::slice::from_ref(&host));
        assert!(text.contains(label), "{access}: {text}");
    }
    assert!(render_account_hosts(&[]).contains("No computers registered"));
}

#[test]
fn lifecycle_codes_follow_the_reason_contract() {
    use whalerein_core::api::LifecycleReceipt;

    let handle = |disposition: &str, reason: Option<&str>| CommandHandle {
        request_id: "r-1".into(),
        command_id: "c-1".into(),
        status: OnlineStatus::Failed,
        model_selection: None,
        message_id: None,
        delivery_id: None,
        lifecycle_receipt: Some(LifecycleReceipt {
            session_id: String::new(),
            parent_session_id: None,
            operation: "create".into(),
            disposition: disposition.into(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: reason.map(str::to_owned),
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        }),
        question_receipt: None,
    };

    let preflight = handle("FAILED", Some("PREFLIGHT_UNSUPPORTED_CAPABILITY"));
    assert_eq!(lifecycle_error_code(&preflight), "unsupported_capability");
    assert_eq!(lifecycle_exit_code(&preflight), 9);

    let invalid = handle("FAILED", Some("INVALID_ARGUMENT"));
    assert_eq!(lifecycle_error_code(&invalid), "invalid_argument");
    assert_eq!(lifecycle_exit_code(&invalid), 2);

    let unreasoned = handle("FAILED", None);
    assert_eq!(lifecycle_error_code(&unreasoned), "operation_failed");
    assert_eq!(lifecycle_exit_code(&unreasoned), 5);
    assert_eq!(lifecycle_error_code(&handle("UNKNOWN", None)), "unknown");
    assert_eq!(lifecycle_error_code(&handle("READY", None)), "internal");
    assert_eq!(lifecycle_exit_code(&handle("READY", None)), 0);
}

#[test]
fn queued_prompt_rows_summarize_text_attachment_and_unavailable_blocks() {
    use whalerein_core::api::{PendingQueue, PendingQueueBlock, PendingQueueItem};

    let queue = PendingQueue {
        session_id: "session-1".into(),
        available: true,
        running: true,
        items: vec![PendingQueueItem {
            item_id: "queue-1".into(),
            placement: "next".into(),
            delivery_id: None,
            blocks: vec![
                PendingQueueBlock::Text {
                    text: "queued".into(),
                },
                PendingQueueBlock::Attachment {
                    media_type: "image/png".into(),
                    name: "diagram.png".into(),
                    size: 3,
                    available: true,
                },
                PendingQueueBlock::Unavailable,
            ],
            actions: vec!["edit".into(), "remove".into()],
        }],
    };
    let text = render_queue(&queue);
    assert!(
        text.contains("queue-1\tnext\tedit,remove\tqueued"),
        "{text}"
    );
    assert!(
        text.contains("[attachment diagram.png image/png]"),
        "{text}"
    );
    assert!(text.contains("[unavailable]"), "{text}");
    assert!(text.contains("A turn is running"));
}

fn tail_message(activity: Option<ToolActivity>) -> ConversationMessage {
    let mut blocks = vec![whalerein_core::conversation::ContentBlock {
        block_id: "text".into(),
        content: Some(content_block::Content::Text(content_block::TextContent {
            text: "body".into(),
        })),
    }];
    if let Some(activity) = activity {
        blocks.push(whalerein_core::conversation::ContentBlock {
            block_id: "tool".into(),
            content: Some(content_block::Content::ToolActivity(activity)),
        });
    }
    ConversationMessage {
        message_id: "m-1".into(),
        role: whalerein_core::conversation::MessageRole::Assistant,
        blocks,
        ..Default::default()
    }
}

fn tool_activity() -> ToolActivity {
    use whalerein_core::conversation::{ToolActivityId, ToolOutcome, ToolState};
    ToolActivity {
        id: ToolActivityId {
            call_id: "call-1".into(),
        },
        name: "Read".into(),
        summary: None,
        order: 1,
        state: ToolState::Running,
        stages: vec![whalerein_core::conversation::ToolStage::Preparation],
        progress: None,
        failure_code: None,
        result: vec![],
        outcome: ToolOutcome::Unspecified,
        attempt: None,
        call_missing: false,
        questions: Vec::new(),
    }
}

#[test]
fn tail_json_carries_the_preview_prefix_and_tool_activity_events() {
    let value = tail_event_json(
        &ViewUpdate::Message {
            message: tail_message(None),
            origin: None,
            preview_prefix: Some(PreviewPrefix {
                text_bytes: 2,
                reasoning_bytes: 1,
            }),
        },
        false,
    )
    .unwrap();
    assert_eq!(value["data"]["event"]["preview_prefix"]["text_bytes"], 2);
    assert_eq!(
        value["data"]["event"]["preview_prefix"]["reasoning_bytes"],
        1
    );

    let activity = tail_event_json(&ViewUpdate::ToolActivity(tool_activity()), false).unwrap();
    assert_eq!(activity["data"]["event"]["type"], "tool_activity");
    assert_eq!(activity["data"]["event"]["stages"][0], "PREPARATION");
}

#[test]
fn tail_renderer_prints_tool_activity_after_closing_an_open_line() {
    let mut renderer = TailRenderer::new(false);
    let attempt = whalerein_core::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt-1".into(),
    };
    renderer.render(&ViewUpdate::Preview {
        attempt,
        block_id: "b-1".into(),
        kind: whalerein_core::conversation::BlockKind::Text,
        text: "partial".into(),
        replace: false,
        incomplete: false,
    });
    let text = renderer.render(&ViewUpdate::ToolActivity(tool_activity()));
    assert!(text.starts_with("\n[tool Read running]"), "{text}");
}

#[test]
fn tail_output_detection_treats_notices_as_visible_and_empty_blocks_as_hidden() {
    let notice = notice_message(NoticeCategory::Retry, NoticeState::Started, None);
    assert!(is_tail_output(
        &ViewUpdate::Message {
            message: notice,
            origin: None,
            preview_prefix: None,
        },
        false
    ));
    let mut blank = tail_message(None);
    blank.blocks[0].content = None;
    assert!(!is_tail_output(
        &ViewUpdate::Message {
            message: blank,
            origin: None,
            preview_prefix: None,
        },
        false
    ));
}

#[test]
fn approval_rows_name_the_owning_instance_when_the_host_reports_one() {
    use whalerein_core::api::ApprovalInfo;

    let approval = ApprovalInfo {
        approval_id: "a-1".into(),
        session_id: "session-1".into(),
        tool_name: "fixture".into(),
        call_id: "call-1".into(),
        reason: "review".into(),
        digest: vec![1; 32],
        version: 3,
        expires_at_unix_ms: 9,
        state: "Pending".into(),
        decision: "Unspecified".into(),
        instance_id: "agent-1".into(),
        review_action: "Change one file".into(),
        review_target: "Sources/App.swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: "complete".into(),
    };
    let text = render_approval(&approval);
    assert!(text.contains("instance: agent-1"), "{text}");
}

#[test]
fn model_catalog_prints_catalog_gaps_and_models_without_a_default_effort() {
    let catalog = whalerein_core::api::ModelCatalog::from(whalerein_proto::ModelCatalog {
        default_selection: Some(whalerein_proto::ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: None,
        }),
        groups: vec![whalerein_proto::ModelProvider {
            id: "provider".into(),
            name: "Provider".into(),
            models: vec![whalerein_proto::ModelEntry {
                id: "model".into(),
                name: "Model".into(),
                efforts: vec![],
                default_effort: String::new(),
            }],
        }],
        failures: vec![],
        effect_scope: "session_and_source_default_attempt".into(),
        complete: false,
    });
    let text = render_models(&catalog);
    assert!(text.contains("MODEL\tPROVIDER\tEFFORT"), "{text}");
    assert!(text.contains("Catalog is incomplete"), "{text}");
    assert!(!text.contains("default="), "{text}");
}

#[test]
fn an_empty_preview_text_is_not_written() {
    use whalerein_core::conversation::{AttemptRef, BlockKind};

    let mut renderer = TailRenderer::new(false);
    let text = renderer.render(&ViewUpdate::Preview {
        attempt: AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-1".into(),
        },
        block_id: "b-1".into(),
        kind: BlockKind::Text,
        text: String::new(),
        replace: false,
        incomplete: false,
    });
    assert_eq!(text, "");
}
