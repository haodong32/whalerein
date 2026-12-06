//! Presentation and recovery guidance for durable send operations.

use std::time::Duration;

use serde_json::{json, Value};
use whalerein_core::api::{InputKind, SendFollowUp, SendOperation, SendReply, SessionKey};
use whalerein_core::{Core, CoreError};

use crate::cli::Command;
use crate::output::{message_json, render_command, sanitize_field, shell_quote, CliOutcome};

pub(super) fn uncertain_send(
    core: &Core,
    command: &Command,
    id: &str,
    target: Option<&SessionKey>,
) -> CliOutcome {
    let mut outcome = CliOutcome::local_failure_with_diagnostic(
        command,
        "unknown",
        format!("Operation {id} is uncertain. Run `whalerein operation recover {id}`."),
        7,
        core.diagnostic_id(),
    );
    outcome.data = Some(json!({"operation_id": id, "target": target, "state": "uncertain"}));
    outcome
}

/// Shell commands for pending input confirmed by the source.
///
/// Only the kinds the Source proved are shown. Approval and question commands
/// are scoped to the original Host and session and safely quoted.
pub(super) fn send_input_commands(target: &SessionKey, kinds: &[InputKind]) -> Vec<String> {
    let host = shell_quote(&target.host_id);
    let session = shell_quote(&target.session_id);
    let mut commands = Vec::new();
    for kind in kinds {
        match kind {
            InputKind::Approval => commands.push(format!(
                "whalerein session approval list {session} --host {host}"
            )),
            InputKind::Question => commands.push(format!(
                "whalerein session question list {session} --host {host}"
            )),
            InputKind::Other => {}
        }
    }
    commands
}

fn send_recovery_command(target: &SessionKey, reference: &str) -> String {
    format!(
        "whalerein session history {} --host {} --message {}",
        shell_quote(&target.session_id),
        shell_quote(&target.host_id),
        shell_quote(reference)
    )
}

pub(super) fn send_followup_data(
    operation: &SendOperation,
    follow: &SendFollowUp,
    show_reasoning: bool,
) -> Value {
    let mut data = json!({
        "operation_id": &operation.operation_id,
        "target": &operation.target,
        "reply": &follow.reply,
    });
    match &follow.reply {
        SendReply::Committed { reference } => {
            data["reference"] = json!(reference.to_token());
        }
        SendReply::InputRequired { kinds, .. } => {
            // Keep the typed kinds at the top level for scripts while the
            // canonical reply object keeps its own tag and fields.
            data["input_kinds"] = json!(kinds);
        }
        SendReply::Pending | SendReply::Uncertain => {}
    }
    if let Some(message) = &follow.message {
        data["message"] = message_json(message, show_reasoning);
    }
    data["read_error"] = match follow.read_error_code() {
        Some(code) => json!(code),
        None => Value::Null,
    };
    data
}

pub(super) fn send_followup_human(
    operation: &SendOperation,
    follow: &SendFollowUp,
    show_reasoning: bool,
) -> String {
    let target = &operation.target;
    let header = format!(
        "Host {} · Session {}\n",
        sanitize_field(&target.host_id),
        sanitize_field(&target.session_id)
    );
    match &follow.reply {
        SendReply::Committed { reference } => {
            let mut out = format!(
                "{}Confirmed committed message {} (operation {}).\n",
                header,
                sanitize_field(reference.message_id()),
                sanitize_field(&operation.operation_id)
            );
            if let Some(message) = &follow.message {
                let body = crate::output::render_committed_blocks(message, show_reasoning);
                if !body.is_empty() {
                    out.push_str(&format!("[{}] {body}\n", message.role.as_str_name()));
                }
                return out;
            }
            let recovery = send_recovery_command(target, &reference.to_token());
            let code = follow.read_error_code().unwrap_or("unavailable");
            if code == "snapshot_required" {
                out.push_str(&format!(
                    "The confirmed message reference is stale ({code}), so its content could not be read. Refresh history and retry the exact read:\n  {recovery}\nDo not resend the message; the submission is already committed.\n"
                ));
            } else {
                out.push_str(&format!(
                    "The reply content could not be read ({code}). The confirmation above still holds; retry the exact read:\n  {recovery}\nDo not resend the message because content was unavailable.\n"
                ));
            }
            out
        }
        SendReply::InputRequired { kinds, session, .. } => {
            let mut out = format!(
                "{}The submitted message is confirmed and requires input (operation {}).\n",
                header,
                sanitize_field(&operation.operation_id)
            );
            let commands = send_input_commands(session, kinds);
            if commands.is_empty() {
                out.push_str(
                    "Review the session's pending input, then continue in the source client. Do not resubmit the message.\n",
                );
            } else {
                out.push_str("Inspect the pending input:\n");
                for command in commands {
                    out.push_str(&format!("  {command}\n"));
                }
                out.push_str("Do not resubmit the message; answer the pending request instead.\n");
            }
            out
        }
        SendReply::Pending => format!(
            "{}Submission {} is confirmed, but the reply is not settled yet. Do not resend it.\nInspect progress with `whalerein session watch {} --host {}` or recover the original operation with `whalerein operation recover {}`.\n",
            header,
            sanitize_field(&operation.operation_id),
            shell_quote(&target.session_id),
            shell_quote(&target.host_id),
            sanitize_field(&operation.operation_id)
        ),
        SendReply::Uncertain => String::new(),
    }
}

/// Keep the durable submission receipt separate from the reply content, so a
/// failed reply read can guide recovery without prompting another send.
pub(super) async fn render_send(
    core: &Core,
    command: &Command,
    operation: SendOperation,
    detach: bool,
    budget: Option<Duration>,
    show_reasoning: bool,
) -> Result<CliOutcome, CoreError> {
    if detach {
        let data = json!({
            "operation_id": &operation.operation_id,
            "target": &operation.target,
            "receipt": &operation.receipt,
            "state": "submission",
        });
        let human = operation
            .receipt
            .as_ref()
            .map_or_else(String::new, render_command);
        return Ok(CliOutcome::success(command, data, human));
    }
    let follow = core
        .follow_send_operation_with_content(operation.clone(), budget.unwrap_or_default())
        .await?;
    if matches!(follow.reply, SendReply::Uncertain) {
        return Ok(uncertain_send(
            core,
            command,
            &operation.operation_id,
            Some(&operation.target),
        ));
    }
    // Following the reply can recover and persist a newer delivery receipt.
    let mut data = send_followup_data(&operation, &follow, show_reasoning);
    data["receipt"] = json!(core.send_operation(&operation.operation_id)?.receipt);
    let human = send_followup_human(&operation, &follow, show_reasoning);
    Ok(CliOutcome::success(command, data, human))
}
