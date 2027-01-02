//! Headless mobile client.
//!
//! Every journey here drives the same `whalerein_core::app_state::AppController` the
//! iOS app uses, so an agent can reproduce mobile state and output without a
//! simulator. `--scenario` selects a deterministic Rust fixture and needs no
//! profile, network or secret store.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use whalerein_core::api::Core;
use whalerein_core::app_state::{
    live_backend, scenario_by_id, scenario_summaries, AppAction, AppController, AppDeliveryChoice,
    AppError, AppEvent, ConversationAvailability, ConversationSnapshot, ErrorCode, ItemState,
    LoadStatus, MutationStatus, QuestionAnswerInput, SessionCreateRequest, SessionRef, StoreScope,
    StoreSnapshot, TimelineItem,
};

use crate::cli::{AppCommand, AppStore, Command, Delivery};
use crate::output::CliOutcome;

/// Bound on how long `app open` waits for the first authoritative projection.
///
/// A cold first attach over a relay can take far longer than a local cache
/// paint; the bound is generous enough for that path while still giving scripts
/// a finite, typed `timeout` (exit 7) instead of an unsettled success. The
/// wait is a wall-clock deadline, not a fixed number of timer ticks, so a slow
/// or loaded machine cannot silently shorten it.
const OPEN_READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Entry point for `--scenario` journeys. No Core, profile or network is opened.
pub async fn run_scenario(
    scenario: &str,
    action: &AppCommand,
    command: &Command,
    json: bool,
    output: &mut (impl Write + Send),
) -> CliOutcome {
    let controller = match AppController::for_scenario(scenario) {
        Ok(controller) => controller,
        Err(error) => return failure(command, &error),
    };
    let host = scenario_by_id(scenario)
        .map(|scenario| scenario.host_id)
        .unwrap_or_default();
    execute(&controller, &host, action, command, json, output).await
}

/// Entry point for a real profile. The controller drives this Core instance.
pub async fn run_live(
    core: &Core,
    host: Option<&str>,
    action: &AppCommand,
    command: &Command,
    json: bool,
    output: &mut (impl Write + Send),
) -> CliOutcome {
    let host = match host {
        Some(host) => host.to_owned(),
        None => match core.resolve_operation_host(None).await {
            Ok(resolved) => resolved,
            Err(error) if action_requires_host(action) => {
                return failure(command, &AppError::from(error));
            }
            Err(_) => String::new(),
        },
    };
    let controller = AppController::new(live_backend(Arc::new(core.clone())));
    execute(&controller, &host, action, command, json, output).await
}

/// Render the compiled-in deterministic scenario catalog.
///
/// The table needs no profile, Core, secret store or network, so the CLI
/// answers `app scenarios` before configuration resolution instead of
/// requiring a signed-in profile.
pub fn scenarios_outcome(command: &Command) -> CliOutcome {
    let scenarios: Vec<Value> = scenario_summaries()
        .into_iter()
        .map(|summary| json!({"id": summary.id, "description": summary.description}))
        .collect();
    let human = scenario_summaries()
        .iter()
        .map(|summary| format!("{}\t{}", summary.id, summary.description))
        .collect::<Vec<_>>()
        .join("\n");
    let data = json!({"schema": "whalerein/app-state/v1", "scenarios": scenarios});
    CliOutcome::success(command, data, human)
}

async fn execute(
    controller: &AppController,
    host: &str,
    action: &AppCommand,
    command: &Command,
    json: bool,
    output: &mut (impl Write + Send),
) -> CliOutcome {
    execute_with_open_budget(
        controller,
        host,
        action,
        command,
        json,
        output,
        OPEN_READY_TIMEOUT,
    )
    .await
}

/// Run one `app` action with an explicit `app open` wait budget.
///
/// Production always passes [`OPEN_READY_TIMEOUT`]; the parameter is a seam so
/// tests can pin the deadline contract without holding a real gate for the full
/// production budget.
async fn execute_with_open_budget(
    controller: &AppController,
    host: &str,
    action: &AppCommand,
    command: &Command,
    json: bool,
    output: &mut (impl Write + Send),
    open_budget: Duration,
) -> CliOutcome {
    match action {
        AppCommand::Scenarios => scenarios_outcome(command),
        AppCommand::Snapshot { store } => {
            let snapshot = controller.snapshot(scope(*store));
            completed(command, &snapshot)
        }
        AppCommand::Refresh => {
            if let Err(error) = controller.dispatch(AppAction::RefreshShell).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Shell))
        }
        AppCommand::Sessions => {
            if let Err(error) = controller
                .dispatch(AppAction::LoadSessions {
                    host_id: host.to_owned(),
                })
                .await
            {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::SessionList))
        }
        AppCommand::Open { session } => {
            let session = SessionRef::new(host.to_owned(), session.clone());
            if let Err(error) = controller
                .dispatch(AppAction::OpenConversation {
                    session: session.clone(),
                })
                .await
            {
                return failure(command, &error);
            }
            if controller.scenario_id().is_none() {
                // Mirror the iOS shell: once the conversation opens, restore the
                // persisted composer draft (text plus staged/remote attachment
                // metadata) from Core. The dispatch is awaited so the snapshot
                // below deterministically includes the restored draft. Draft
                // restoration is best effort: an unreadable or corrupt draft
                // must never fail an otherwise healthy open, so the error is
                // deliberately ignored and the conversation keeps `draft: null`.
                //
                // Scenario fixtures seed their draft directly into the
                // projection and have no persisted draft store to reload; they
                // keep their seeded composer state untouched.
                let _ = controller.dispatch(AppAction::LoadDraft { session }).await;
            }
            wait_ready(controller, open_budget).await;
            let snapshot = controller.snapshot(StoreScope::Conversation);
            if let StoreSnapshot::Conversation(conversation) = &snapshot {
                if let Some((error, message)) = open_projection_failure(conversation) {
                    return failure_with_snapshot(
                        command,
                        &snapshot,
                        error.code.as_str(),
                        exit_code(error.code),
                        message,
                    );
                }
            }
            completed(command, &snapshot)
        }
        AppCommand::Models => {
            if let Err(error) = controller.dispatch(AppAction::LoadModelCatalog).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::SessionManagement))
        }
        AppCommand::SelectModel {
            provider,
            model,
            effort,
            session,
        } => {
            let action = match session {
                Some(session_id) => {
                    let session = SessionRef::new(host.to_owned(), session_id.clone());
                    // The CLI is one-shot: a fresh controller has no inspection
                    // catalog for the target session, and SelectModelAt refuses
                    // an uncontained choice before any Host call. Preload the
                    // targeted session's catalog (the same sequence iOS runs)
                    // so `--session` works for non-active or unopened sessions
                    // and an unknown session surfaces the catalog read's own
                    // error (e.g. not_found) instead of stale_catalog.
                    if let Err(error) = controller
                        .dispatch(AppAction::LoadSessionModelCatalog {
                            session: session.clone(),
                        })
                        .await
                    {
                        return failure(command, &error);
                    }
                    // Best-effort passive model read so the inspected badge is
                    // populated like iOS; it does not gate the selection.
                    let _ = controller
                        .dispatch(AppAction::LoadSessionModel {
                            session: session.clone(),
                        })
                        .await;
                    AppAction::SelectModelAt {
                        session,
                        provider: provider.clone(),
                        model: model.clone(),
                        effort: effort.clone(),
                    }
                }
                None => AppAction::SelectModel {
                    provider: provider.clone(),
                    model: model.clone(),
                    effort: effort.clone(),
                },
            };
            if let Err(error) = controller.dispatch(action).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::SessionManagement))
        }
        AppCommand::Create {
            cwd,
            agent_preset,
            instance_id,
        } => {
            if let Err(error) = controller
                .dispatch(AppAction::CreateSession {
                    host_id: host.to_owned(),
                    request: SessionCreateRequest {
                        cwd: cwd.clone(),
                        workspace_id: None,
                        agent_preset: agent_preset.clone(),
                        preferred_session_id: None,
                        instance_id: instance_id.clone(),
                    },
                })
                .await
            {
                return failure(command, &error);
            }
            let snapshot = controller.snapshot(StoreScope::SessionManagement);
            if let StoreSnapshot::SessionManagement(management) = &snapshot {
                if let Some((code, exit, message)) = lifecycle_projection_failure(
                    management.create.status,
                    management.create.reason_code.as_deref(),
                    management.create.error.as_ref(),
                ) {
                    return failure_with_snapshot(command, &snapshot, &code, exit, message);
                }
            }
            completed(command, &snapshot)
        }
        AppCommand::Fork => {
            let session = match controller.snapshot(StoreScope::Conversation) {
                StoreSnapshot::Conversation(snapshot) => snapshot.session,
                other => match other {
                    StoreSnapshot::All(all) => all.conversation.session,
                    _ => None,
                },
            };
            let Some(session) = session else {
                return failure(command, &AppError::new(ErrorCode::NotOpen));
            };
            if let Err(error) = controller
                .dispatch(AppAction::ForkSessionAt { session })
                .await
            {
                return failure(command, &error);
            }
            let snapshot = controller.snapshot(StoreScope::SessionManagement);
            if let StoreSnapshot::SessionManagement(management) = &snapshot {
                if let Some((code, exit, message)) = lifecycle_projection_failure(
                    management.fork.status,
                    management.fork.reason_code.as_deref(),
                    management.fork.error.as_ref(),
                ) {
                    return failure_with_snapshot(command, &snapshot, &code, exit, message);
                }
            }
            completed(command, &snapshot)
        }
        AppCommand::OlderHistory => {
            if let Err(error) = controller.dispatch(AppAction::LoadOlderHistory).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Queue => {
            if let Err(error) = controller.dispatch(AppAction::RefreshQueue).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Interrupt => {
            if let Err(error) = controller.dispatch(AppAction::Interrupt).await {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Send { text, delivery } => {
            let delivery = match delivery {
                Some(delivery) => delivery_choice(*delivery),
                None => effective_delivery(controller),
            };
            if let Err(error) = controller
                .dispatch(AppAction::SendMessage {
                    text: text.clone(),
                    delivery,
                })
                .await
            {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Approve { approval_id } => {
            if let Err(error) = controller
                .dispatch(AppAction::Approve {
                    approval_id: approval_id.clone(),
                })
                .await
            {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Reject { approval_id } => {
            if let Err(error) = controller
                .dispatch(AppAction::Reject {
                    approval_id: approval_id.clone(),
                })
                .await
            {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::Answer { batch_id, answers } => {
            let answers = match parse_answers(answers) {
                Ok(answers) => answers,
                Err(error) => return failure(command, &error),
            };
            if let Err(error) = controller
                .dispatch(AppAction::AnswerQuestions {
                    batch_id: batch_id.clone(),
                    answers,
                })
                .await
            {
                return failure(command, &error);
            }
            completed(command, &controller.snapshot(StoreScope::Conversation))
        }
        AppCommand::AckAlert { event_id } => {
            if let Err(error) = controller
                .dispatch(AppAction::AckSessionAlert {
                    event_id: event_id.clone(),
                })
                .await
            {
                return failure(command, &error);
            }
            // The reminder lives in the Shell projection, so acknowledge and
            // print it there. An unknown id is a safe no-op and still succeeds.
            completed(command, &controller.snapshot(StoreScope::Shell))
        }
        AppCommand::Watch { seconds } => watch(controller, *seconds, command, json, output).await,
    }
}

async fn wait_ready(controller: &AppController, budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if let StoreSnapshot::Conversation(snapshot) = controller.snapshot(StoreScope::Conversation)
        {
            if snapshot.status == LoadStatus::Failed {
                return;
            }
            if snapshot.session.is_some()
                && snapshot.status == LoadStatus::Ready
                && initial_history_settled(&snapshot)
            {
                return;
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10).min(deadline - now)).await;
    }
}

/// A State event or cache-first paint can mark the conversation ready before
/// the first live bounded history page settles. Wait until any cached baseline
/// is superseded by the live attach (or an offline/error state) and the first
/// page settles so `app open` reports the authoritative projection.
fn initial_history_settled(snapshot: &ConversationSnapshot) -> bool {
    if snapshot.history.cached
        && snapshot.availability == whalerein_core::app_state::ConversationAvailability::Live
        && snapshot.error.is_none()
    {
        return false;
    }
    !snapshot.history.loading
        && (snapshot.history.complete
            || snapshot.history.error.is_some()
            || snapshot.history.window_capped
            || !snapshot.timeline.is_empty())
}

async fn watch(
    controller: &AppController,
    seconds: f64,
    command: &Command,
    json: bool,
    output: &mut (impl Write + Send),
) -> CliOutcome {
    if !seconds.is_finite() {
        return failure(command, &AppError::new(ErrorCode::InvalidInput));
    }
    let mut events = controller.subscribe_events();
    if controller.scenario_id().is_some() {
        // A one-shot scenario process has no background traffic of its own, and
        // its seeded stores were populated before this receiver existed. Replay
        // the current projection once after subscribing so the stream carries
        // the complete establishing StoreSnapshots instead of only a transient
        // Shell refresh.
        controller.publish_current_snapshots();
    } else {
        // A live one-shot controller starts cold. Cold-start it through the
        // normal controller entry point so the cache-first projection and later
        // transitions reach the stream; a local shell-read failure is reported
        // instead of exiting successfully with an empty stream.
        if let Err(error) = controller.dispatch(AppAction::Bootstrap).await {
            return failure(command, &error);
        }
    }
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs_f64(seconds.clamp(0.05, 900.0));
    let mut count = 0usize;
    let mut closed = false;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            received = events.recv() => match received {
                Ok(event) => {
                    let line = if json {
                        match serde_json::to_string(&event) {
                            Ok(serialized) => format!("{serialized}\n"),
                            Err(_) => continue,
                        }
                    } else {
                        format!("{}\n", render_event(&event))
                    };
                    match crate::stream::write_all(output, line.as_bytes()) {
                        Ok(()) => count += 1,
                        Err(crate::stream::WriteFailure::Closed) => {
                            closed = true;
                            break;
                        }
                        Err(crate::stream::WriteFailure::Failed(error)) => {
                            return CliOutcome::local_failure(
                                command,
                                "internal",
                                format!("Failed writing app watch output: {error}"),
                                1,
                            );
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
        }
    }
    let human = String::new();
    let mut data = json!({
        "schema": "whalerein/app-state/v1",
        "events": count,
        "scenario": controller.scenario_id(),
    });
    if closed {
        data["closed"] = json!(true);
    }
    CliOutcome::success(command, data, human)
}

fn render_event(event: &AppEvent) -> String {
    match event {
        AppEvent::Snapshot(snapshot) => format!("[snapshot] {}", scope_label(snapshot)),
        AppEvent::Delta(delta) => format!("[delta] {delta:?}"),
    }
}

fn delivery_choice(delivery: Delivery) -> AppDeliveryChoice {
    match delivery {
        Delivery::StartIfIdle => AppDeliveryChoice::Send,
        Delivery::EnqueueAfterRun => AppDeliveryChoice::Queue,
        Delivery::Steer => AppDeliveryChoice::Steer,
    }
}

fn action_requires_host(action: &AppCommand) -> bool {
    matches!(
        action,
        AppCommand::Sessions
            | AppCommand::Open { .. }
            | AppCommand::Create { .. }
            | AppCommand::SelectModel {
                session: Some(_),
                ..
            }
    )
}

fn effective_delivery(controller: &AppController) -> AppDeliveryChoice {
    match controller.snapshot(StoreScope::Conversation) {
        StoreSnapshot::Conversation(snapshot) => {
            let projected = if snapshot.running {
                snapshot.delivery.running
            } else {
                snapshot.delivery.idle
            };
            projected
                .or(snapshot.delivery.selected)
                .or(snapshot.delivery.default_choice)
                .unwrap_or(if snapshot.running {
                    AppDeliveryChoice::Queue
                } else {
                    AppDeliveryChoice::Send
                })
        }
        _ => AppDeliveryChoice::Send,
    }
}

fn scope(store: AppStore) -> StoreScope {
    match store {
        AppStore::All => StoreScope::All,
        AppStore::Shell => StoreScope::Shell,
        AppStore::Sessions => StoreScope::SessionList,
        AppStore::Conversation => StoreScope::Conversation,
        AppStore::Management => StoreScope::SessionManagement,
        AppStore::Attachments => StoreScope::Attachments,
        AppStore::Diagnostics => StoreScope::Diagnostics,
        AppStore::RemoteBrowser => StoreScope::RemoteBrowser,
    }
}

fn parse_answers(values: &[String]) -> Result<Vec<QuestionAnswerInput>, AppError> {
    values
        .iter()
        .map(|value| {
            let (id, labels) = value
                .split_once('=')
                .ok_or_else(|| AppError::new(ErrorCode::InvalidInput))?;
            if id.is_empty() {
                return Err(AppError::new(ErrorCode::InvalidInput));
            }
            Ok(QuestionAnswerInput {
                id: id.to_owned(),
                selected: labels
                    .split(',')
                    .filter(|label| !label.is_empty())
                    .map(str::to_owned)
                    .collect(),
                custom: None,
            })
        })
        .collect()
}

fn completed(command: &Command, snapshot: &StoreSnapshot) -> CliOutcome {
    let data = snapshot_data(snapshot);
    CliOutcome::success(command, data, render_snapshot(snapshot))
}

fn scope_label(snapshot: &StoreSnapshot) -> &'static str {
    match snapshot {
        StoreSnapshot::Shell(_) => "shell",
        StoreSnapshot::SessionList(_) => "session_list",
        StoreSnapshot::Conversation(_) => "conversation",
        StoreSnapshot::SessionManagement(_) => "session_management",
        StoreSnapshot::Attachments(_) => "attachments",
        StoreSnapshot::Diagnostics(_) => "diagnostics",
        StoreSnapshot::RemoteBrowser(_) => "remote_browser",
        StoreSnapshot::All(_) => "all",
    }
}

fn item_state_label(item: &TimelineItem) -> &'static str {
    match item.state {
        ItemState::Committed => "committed",
        ItemState::Pending => "pending",
        ItemState::Failed => "failed",
        ItemState::Interrupted => "interrupted",
        ItemState::Uncertain => "uncertain",
    }
}

fn item_text(item: &TimelineItem) -> String {
    use whalerein_core::app_state::BlockPayload;
    item.blocks
        .iter()
        .find_map(|block| match &block.payload {
            BlockPayload::Text { text } | BlockPayload::Reasoning { text } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn failure(command: &Command, error: &AppError) -> CliOutcome {
    let exit = exit_code(error.code);
    CliOutcome::local_failure(command, error.code.as_str(), error.to_string(), exit)
}

fn snapshot_data(snapshot: &StoreSnapshot) -> Value {
    let value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    json!({"schema": "whalerein/app-state/v1", "snapshot": value})
}

fn failure_with_snapshot(
    command: &Command,
    snapshot: &StoreSnapshot,
    code: &str,
    exit: u8,
    message: String,
) -> CliOutcome {
    let mut outcome = CliOutcome::local_failure(command, code, message.clone(), exit);
    outcome.data = Some(snapshot_data(snapshot));
    outcome.human = format!("error: {message} ({code})\n{}", render_snapshot(snapshot));
    outcome
}

/// Map one projected lifecycle result to the same CLI failure contract as
/// `session create`/`session fork`. A dispatch that returned Ok with a
/// FAILED/UNKNOWN Host receipt is still a failed command.
fn lifecycle_projection_failure(
    status: MutationStatus,
    reason_code: Option<&str>,
    error: Option<&AppError>,
) -> Option<(String, u8, String)> {
    match status {
        MutationStatus::Failed => {
            if let Some(reason) = reason_code {
                let code = crate::output::lifecycle_reason_error_code(reason)
                    .unwrap_or("operation_failed");
                let exit = crate::output::lifecycle_reason_exit_code(reason);
                Some((
                    code.to_owned(),
                    exit,
                    format!("Host reported failure: {reason}"),
                ))
            } else if let Some(error) = error {
                Some((
                    error.code.as_str().to_owned(),
                    exit_code(error.code),
                    format!("Host reported failure: {error}"),
                ))
            } else {
                Some((
                    "operation_failed".to_owned(),
                    5,
                    "Host reported failure without a reason".to_owned(),
                ))
            }
        }
        MutationStatus::Uncertain => Some((
            "unknown".to_owned(),
            7,
            "Host reported an uncertain outcome; reconcile before retrying".to_owned(),
        )),
        MutationStatus::Idle | MutationStatus::Submitting | MutationStatus::Confirmed => None,
    }
}

/// An initial history-open failure is the most specific open failure; otherwise
/// use the caller's context-specific message.
fn open_message_with_history(
    snapshot: &ConversationSnapshot,
    fallback: impl FnOnce() -> String,
) -> String {
    snapshot
        .history
        .error
        .as_ref()
        .map_or_else(fallback, |history_error| {
            format!("Conversation history failed to open: {history_error}")
        })
}

/// `app open` waits for the first projection. A failed, non-live or still
/// loading projection is not a successful open even when the dispatch itself
/// returned Ok.
fn open_projection_failure(snapshot: &ConversationSnapshot) -> Option<(AppError, String)> {
    match snapshot.status {
        LoadStatus::Failed => {
            let error = snapshot
                .error
                .clone()
                .or_else(|| snapshot.history.error.clone())
                .unwrap_or_else(|| AppError::new(ErrorCode::Unavailable));
            let message = open_message_with_history(snapshot, || {
                snapshot.error.as_ref().map_or_else(
                    || "Conversation failed to open".to_owned(),
                    |error| format!("Conversation failed to open: {error}"),
                )
            });
            Some((error, message))
        }
        LoadStatus::Loading => Some((
            AppError::new(ErrorCode::Timeout),
            "Conversation did not become ready".to_owned(),
        )),
        LoadStatus::Idle => Some((
            AppError::new(ErrorCode::NotOpen),
            "Conversation did not open".to_owned(),
        )),
        LoadStatus::Ready => {
            if let Some(error) = &snapshot.error {
                let message = open_message_with_history(snapshot, || {
                    format!("Conversation is unavailable: {error}")
                });
                return Some((error.clone(), message));
            }
            if snapshot.availability != ConversationAvailability::Live {
                let message = open_message_with_history(snapshot, || {
                    format!("Conversation is not live ({:?})", snapshot.availability)
                });
                return Some((AppError::new(ErrorCode::Unavailable), message));
            }
            if !initial_history_settled(snapshot) {
                // The conversation itself is live and ready; only the bounded
                // wait for its first history page elapsed. That is the timeout
                // band (7), not Host/transport unavailability (5), so a caller
                // retries or raises its budget instead of retargeting a healthy
                // Host.
                return Some((
                    AppError::new(ErrorCode::Timeout),
                    "Conversation history did not settle after opening".to_owned(),
                ));
            }
            None
        }
    }
}

/// Process exit status for one Core failure code.
///
/// The bands are the stable CLI output contract (`docs/architecture/cli.md`,
/// `apps/cli/README.md`): 1 internal, 2 caller input or configuration rejected
/// before any Host effect, 3 not found, 4 identity or authorization mismatch,
/// 5 Host or transport unavailable, 6 Host rejection, 7 expired or uncertain
/// outcome, 8 conflict or retryable pending state, 9 unsupported or
/// incompatible.
///
/// The Standalone failure codes follow the same bands as their Wire
/// counterparts: `InvitationInvalid`/`InsecureDowngrade` reject caller-supplied
/// configuration (2, like `invalid_argument`), `TlsUntrusted`/
/// `LocalNetworkDenied` are transport availability failures (5, like
/// `unavailable`), `ServerMismatch` is an identity mismatch (4, like
/// `unauthorized`/`not_paired`), and `InvitationExpired` is an expired
/// credential (7, like Wire `expired`).
///
/// `failure_exit_codes_match_the_wire_and_core_tables` pins the whole table.
fn exit_code(code: ErrorCode) -> u8 {
    match code {
        ErrorCode::InvalidInput
        | ErrorCode::SelectionRequired
        | ErrorCode::Cancelled
        | ErrorCode::NotOpen
        | ErrorCode::StaleCatalog
        | ErrorCode::InvitationInvalid
        | ErrorCode::InsecureDowngrade => 2,
        ErrorCode::NotFound => 3,
        ErrorCode::Unauthorized
        | ErrorCode::AuthenticationRequired
        | ErrorCode::AuthorizationExpired
        | ErrorCode::Revoked
        | ErrorCode::NotPaired
        | ErrorCode::ServerMismatch => 4,
        ErrorCode::HostOffline
        | ErrorCode::Unavailable
        | ErrorCode::PayloadTooLarge
        | ErrorCode::TlsUntrusted
        | ErrorCode::LocalNetworkDenied => 5,
        ErrorCode::HostRejected => 6,
        ErrorCode::Timeout | ErrorCode::UnknownResult | ErrorCode::InvitationExpired => 7,
        ErrorCode::Conflict
        | ErrorCode::QuotaExhausted
        | ErrorCode::DeviceQuotaExceeded
        | ErrorCode::RemovalReviewRequired
        | ErrorCode::InstanceUnavailable
        | ErrorCode::ApprovalDigestMismatch
        | ErrorCode::ChannelMismatch
        | ErrorCode::RateLimited => 8,
        ErrorCode::Unsupported | ErrorCode::ProtocolIncompatible | ErrorCode::UnknownScenario => 9,
        ErrorCode::Internal | ErrorCode::Other => 1,
    }
}

fn render_snapshot(snapshot: &StoreSnapshot) -> String {
    match snapshot {
        StoreSnapshot::Shell(snapshot) => format!(
            "auth: {:?}\nhosts: {}\nactive: {}\nrecovery: {}",
            snapshot.auth,
            snapshot.hosts.len(),
            snapshot.active_host.as_deref().unwrap_or("-"),
            snapshot.recovery.len()
        ),
        StoreSnapshot::SessionList(snapshot) => {
            let mut lines = vec![format!(
                "host: {} rows: {} cached: {} archived: {}",
                snapshot.host_id,
                snapshot.rows.len(),
                snapshot.showing_cached,
                snapshot.archived_count
            )];
            for row in &snapshot.rows {
                lines.push(format!(
                    "{}\t{}\t{}",
                    row.session_id,
                    if row.running { "running" } else { "idle" },
                    row.title
                ));
            }
            lines.join("\n")
        }
        StoreSnapshot::Conversation(snapshot) => {
            let mut lines = vec![format!(
                "status: {:?} messages: {} approvals: {} questions: {} queue: {}",
                snapshot.status,
                snapshot.timeline.len(),
                snapshot.approvals.len(),
                snapshot.questions.batches.len(),
                snapshot
                    .queue
                    .as_ref()
                    .map(|queue| queue.items.len())
                    .unwrap_or(0)
            )];
            for item in &snapshot.timeline {
                lines.push(format!(
                    "{:?}\t{}\t{}",
                    item.role,
                    item_state_label(item),
                    item_text(item)
                ));
            }
            for block in &snapshot.preview.blocks {
                lines.push(format!("[live]\t{}", block.text));
            }
            lines.join("\n")
        }
        StoreSnapshot::SessionManagement(snapshot) => {
            let mut lines = vec![format!(
                "catalog: {:?} stale: {}",
                snapshot.catalog_status,
                snapshot.picker.as_ref().is_some_and(|picker| picker.stale)
            )];
            if snapshot.create.status != MutationStatus::Idle
                || snapshot.create.session_id.is_some()
                || snapshot.create.error.is_some()
                || snapshot.create.reason_code.is_some()
            {
                lines.push(format!(
                    "create: {:?} session: {} error: {} reason: {}",
                    snapshot.create.status,
                    snapshot.create.session_id.as_deref().unwrap_or("-"),
                    snapshot
                        .create
                        .error
                        .as_ref()
                        .map(|error| error.code.as_str())
                        .unwrap_or("-"),
                    snapshot.create.reason_code.as_deref().unwrap_or("-")
                ));
            }
            if snapshot.fork.status != MutationStatus::Idle
                || snapshot.fork.child_session_id.is_some()
                || snapshot.fork.error.is_some()
                || snapshot.fork.reason_code.is_some()
            {
                lines.push(format!(
                    "fork: {:?} parent: {} child: {} error: {} reason: {}",
                    snapshot.fork.status,
                    snapshot.fork.parent_session_id.as_deref().unwrap_or("-"),
                    snapshot.fork.child_session_id.as_deref().unwrap_or("-"),
                    snapshot
                        .fork
                        .error
                        .as_ref()
                        .map(|error| error.code.as_str())
                        .unwrap_or("-"),
                    snapshot.fork.reason_code.as_deref().unwrap_or("-")
                ));
            }
            if let Some(retained) = &snapshot.retained_mutation {
                lines.push(format!(
                    "retained: {} host: {} session: {}",
                    retained.kind, retained.host_id, retained.session_id
                ));
            }
            if let Some(picker) = &snapshot.picker {
                lines.push(format!(
                    "groups: {} models: {} effective: {}",
                    picker.groups.len(),
                    picker
                        .groups
                        .iter()
                        .map(|group| group.models.len())
                        .sum::<usize>(),
                    picker
                        .effective
                        .as_ref()
                        .map(|badge| badge.model_name.clone())
                        .unwrap_or_else(|| "-".to_owned())
                ));
                if let Some(effective) = &picker.effective {
                    lines.push(format!(
                        "effort: {}",
                        effective.effort_name.as_deref().unwrap_or("-")
                    ));
                }
            }
            lines.join("\n")
        }
        StoreSnapshot::Attachments(snapshot) => {
            let mut lines = vec![format!("transfers: {}", snapshot.transfers.len())];
            for transfer in &snapshot.transfers {
                lines.push(format!(
                    "{}\t{:?}\t{}/{}",
                    transfer.name, transfer.state, transfer.received, transfer.total
                ));
            }
            lines.join("\n")
        }
        StoreSnapshot::Diagnostics(snapshot) => format!(
            "capture: {}\nhosts: {}\nbytes: {}",
            snapshot.capture_id.as_deref().unwrap_or("-"),
            snapshot.host_labels.len(),
            snapshot.document_bytes
        ),
        StoreSnapshot::RemoteBrowser(snapshot) => format!(
            "host: {}\npath: {}\nentries: {}\nstate: {:?}",
            snapshot.host_id,
            snapshot.current_path,
            snapshot.entries.len(),
            snapshot.load_state
        ),
        StoreSnapshot::All(all) => [
            render_snapshot(&StoreSnapshot::Shell(all.shell.clone())),
            render_snapshot(&StoreSnapshot::SessionList(all.session_list.clone())),
            render_snapshot(&StoreSnapshot::Conversation(all.conversation.clone())),
            render_snapshot(&StoreSnapshot::SessionManagement(
                all.session_management.clone(),
            )),
            render_snapshot(&StoreSnapshot::Attachments(all.attachments.clone())),
            render_snapshot(&StoreSnapshot::Diagnostics(all.diagnostics.clone())),
            render_snapshot(&StoreSnapshot::RemoteBrowser(all.remote_browser.clone())),
        ]
        .join("\n---\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> Command {
        Command::App {
            scenario: Some("conversation.idle-ready".to_owned()),
            action: AppCommand::Snapshot {
                store: AppStore::All,
            },
        }
    }

    fn watch_ndjson(output: &[u8]) -> Vec<Value> {
        String::from_utf8(output.to_vec())
            .expect("watch output is UTF-8")
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|error| panic!("invalid NDJSON line {line:?}: {error}"))
            })
            .collect()
    }

    fn establishing_snapshot<'a>(events: &'a [Value], store: &str) -> &'a Value {
        events
            .iter()
            .find(|event| event["channel"] == "snapshot" && event["store"] == store)
            .unwrap_or_else(|| panic!("the stream never established the {store} store: {events:?}"))
    }

    #[tokio::test]
    async fn scenario_snapshot_is_the_mobile_snapshot_document() {
        let mut output = Vec::new();
        let outcome = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Snapshot {
                store: AppStore::All,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        assert_eq!(data["schema"], "whalerein/app-state/v1");
        assert_eq!(data["snapshot"]["store"], "all");
        assert_eq!(
            data["snapshot"]["state"]["conversation"]["session"]["session_id"],
            "session-idle"
        );
        assert_eq!(
            data["snapshot"]["state"]["session_management"]["catalog"]["complete"],
            true
        );
        assert!(outcome.human.contains("Release checklist"));
    }

    /// Pins the projection contract the Standalone redesign extends: the
    /// `whalerein app --json` envelope is Core's `StoreSnapshot` document
    /// unchanged, so the new `HostRow` identity fields mobile renders
    /// (`fingerprint`, `access_origin`) reach CLI consumers verbatim.
    #[tokio::test]
    async fn app_json_projection_pins_standalone_host_identity() {
        let fixture = serde_json::json!({
            "host_id": "studio-mac",
            "active_session": "session-standalone",
            "sessions": [],
            "conversation": []
        })
        .to_string();
        let controller = AppController::for_fixture(&fixture).expect("fixture controller");
        let snapshot = controller.snapshot(StoreScope::Shell);
        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "studio-mac",
            &AppCommand::Snapshot {
                store: AppStore::Shell,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        assert_eq!(data["schema"], "whalerein/app-state/v1");
        assert_eq!(
            data["snapshot"],
            serde_json::to_value(&snapshot).expect("core snapshot"),
            "the envelope must carry the Core document unchanged"
        );
        let host = &data["snapshot"]["state"]["hosts"][0];
        assert_eq!(host["host_id"], "studio-mac");
        assert_eq!(host["fingerprint"], "fixture");
        assert_eq!(host["access_origin"], "https://access.standalone.test/");
    }

    /// The next-attention projection reaches CLI consumers verbatim. Agent
    /// tooling reads the same envelope mobile renders, so a shell joining the
    /// session list itself would be the only place the two could disagree.
    #[tokio::test]
    async fn app_json_projection_carries_the_next_attention_session() {
        let session = |session_id: &str, title: &str, updated: i64, needs_confirmation: bool| {
            json!({
                "session_id": session_id,
                "title": title,
                "cwd": "/work/whalerein",
                "created_at_unix_ms": updated - 1_000,
                "updated_at_unix_ms": updated,
                "running": false,
                "agent_available": true,
                "blank": false,
                "parent_session_id": "",
                "origin": "native",
                "history_cursor": "",
                "queued_prompts": 0,
                "archived": false,
                "instance_id": "agent-1",
                "needs_confirmation": needs_confirmation,
            })
        };
        let fixture = json!({
            "host_id": "host-fixture",
            "active_session": "session-idle",
            "sessions": [
                session("session-idle", "Release checklist", 2_000, false),
                session("session-other", "Investigate flake", 1_500, true),
            ],
            "conversation": [],
        })
        .to_string();
        let controller = AppController::for_fixture(&fixture).expect("fixture controller");
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-fixture", "session-idle"),
            })
            .await
            .expect("open the idle session");

        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "host-fixture",
            &AppCommand::Snapshot {
                store: AppStore::Conversation,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        // A store-scoped snapshot carries its fields directly under `state`.
        let conversation = &data["snapshot"]["state"];
        assert_eq!(conversation["session"]["session_id"], "session-idle");
        assert_eq!(
            conversation["next_attention_session"]["session"]["session_id"], "session-other",
            "the other waiting session of the active Host must reach the envelope"
        );
        assert_eq!(
            conversation["next_attention_session"]["title"], "Investigate flake",
            "the target carries its title so a shell never joins the list"
        );

        // Without an open conversation there is no target, and the key is
        // omitted rather than serialized as a null the consumer must special-case.
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close the conversation");
        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "host-fixture",
            &AppCommand::Snapshot {
                store: AppStore::Conversation,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        let data = outcome.data.expect("data");
        assert!(
            data["snapshot"]["state"]
                .get("next_attention_session")
                .is_none(),
            "the projection is omitted when no conversation is open"
        );
    }

    /// A Cloud host row keeps the pinned `fingerprint` but has no Standalone
    /// origin; Core omits the `None` field instead of serializing `null`, and
    /// the CLI projection must preserve that shape rather than invent one.
    #[tokio::test]
    async fn app_json_projection_omits_standalone_origin_on_cloud_rows() {
        let mut output = Vec::new();
        let outcome = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Snapshot {
                store: AppStore::Shell,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        let host = &data["snapshot"]["state"]["hosts"][0];
        assert_eq!(host["host_id"], "host-local");
        assert_eq!(host["fingerprint"], "fingerprint");
        assert!(
            host.get("access_origin").is_none(),
            "Cloud rows must not expose a Standalone origin: {host}"
        );
    }

    #[tokio::test]
    async fn scenarios_lists_the_deterministic_catalog() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "host-local",
            &AppCommand::Scenarios,
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        let scenarios = data["scenarios"].as_array().expect("scenarios");
        assert!(scenarios
            .iter()
            .any(|entry| { entry["id"] == "conversation.idle-ready" }));
        assert!(outcome.human.contains("conversation.idle-ready"));
    }

    /// Pins the CLI projection of the Core-owned activity contract: the phase
    /// spelling, the deterministic 32-hex route key, every display label and
    /// the focused session's title (never another session's title).
    #[tokio::test]
    async fn activity_scenarios_project_phase_route_key_and_labels() {
        let mut output = Vec::new();
        let outcome = run_scenario(
            "activity.awaiting-approval",
            &AppCommand::Snapshot {
                store: AppStore::Conversation,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        assert_eq!(data["snapshot"]["store"], "conversation");
        let activity = &data["snapshot"]["state"]["activity"];
        assert_eq!(activity["phase"], "awaiting_approval");
        let route_key = activity["route_key"].as_str().expect("route key");
        assert_eq!(route_key.len(), 32, "route key must be truncated SHA-256");
        assert!(
            route_key
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "route key must be lowercase hex: {route_key}"
        );
        assert_eq!(activity["pending_count"], 1);
        assert_eq!(activity["title"], "Ship the activity projection");
        assert_eq!(activity["host_label"], "Local Host");
        assert_eq!(activity["agent_label"], "DSH");
        assert_eq!(activity["workspace_label"], "whalerein");
        assert_eq!(
            activity["session"]["session_id"], "session-activity",
            "the projection must describe the focused session"
        );

        // A focused session never borrows another session's title.
        let multi = run_scenario(
            "activity.multi-session",
            &AppCommand::Snapshot {
                store: AppStore::Conversation,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(multi.exit, 0);
        let data = multi.data.expect("data");
        let activity = &data["snapshot"]["state"]["activity"];
        assert_eq!(activity["session"]["session_id"], "session-activity");
        assert_eq!(activity["title"], "Ship the activity projection");
        assert_ne!(activity["title"], "Background flake hunt");
    }

    /// An unknown reminder id is a safe no-op: the command still succeeds with
    /// the unchanged Shell projection and publishes nothing.
    #[tokio::test]
    async fn ack_alert_on_an_unknown_id_is_a_safe_noop() {
        let controller = AppController::for_scenario("activity.running").expect("controller");
        let before =
            serde_json::to_value(controller.snapshot(StoreScope::Shell)).expect("snapshot");
        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "host-local",
            &AppCommand::AckAlert {
                event_id: "unknown-event".to_owned(),
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        assert_eq!(data["snapshot"]["store"], "shell");
        assert_eq!(data["snapshot"]["state"]["session_alerts"], json!([]));
        assert_eq!(
            data["snapshot"], before,
            "an unknown id must leave the projection untouched"
        );
        assert!(outcome.human.contains("auth:"));
    }

    #[tokio::test]
    async fn fork_reports_the_child_of_the_open_conversation() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        let mut output = Vec::new();
        let outcome = execute(
            &controller,
            "host-local",
            &AppCommand::Fork,
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        assert_eq!(data["snapshot"]["store"], "session_management");
        assert_eq!(
            data["snapshot"]["state"]["fork"]["child_session_id"],
            "session-idle-fork"
        );
        assert!(
            outcome.human.contains("fork: Confirmed"),
            "human output must name the fork result: {}",
            outcome.human
        );
        assert!(
            outcome.human.contains("session-idle-fork"),
            "human output must print the forked child id: {}",
            outcome.human
        );
    }

    #[test]
    fn projected_lifecycle_failures_match_session_command_exit_codes() {
        let failed =
            lifecycle_projection_failure(MutationStatus::Failed, Some("WORKSPACE_NOT_FOUND"), None)
                .expect("failed projection");
        assert_eq!(failed.0, "not_found");
        assert_eq!(failed.1, 3);
        assert!(failed.2.contains("WORKSPACE_NOT_FOUND"));

        let unknown =
            lifecycle_projection_failure(MutationStatus::Uncertain, None, None).expect("unknown");
        assert_eq!(unknown.0, "unknown");
        assert_eq!(unknown.1, 7);

        assert!(lifecycle_projection_failure(MutationStatus::Confirmed, None, None).is_none());
    }

    #[test]
    fn open_projection_failures_cover_failed_loading_and_offline_and_allow_capped() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let StoreSnapshot::Conversation(mut snapshot) =
            controller.snapshot(StoreScope::Conversation)
        else {
            panic!("conversation snapshot");
        };
        assert!(open_projection_failure(&snapshot).is_none());

        snapshot.status = LoadStatus::Failed;
        snapshot.error = Some(AppError::new(ErrorCode::Unavailable));
        assert_eq!(
            open_projection_failure(&snapshot).expect("failed").0.code,
            ErrorCode::Unavailable
        );

        snapshot.status = LoadStatus::Loading;
        snapshot.error = None;
        assert_eq!(
            open_projection_failure(&snapshot).expect("loading").0.code,
            ErrorCode::Timeout
        );

        snapshot.status = LoadStatus::Ready;
        snapshot.availability = ConversationAvailability::HostOffline;
        assert_eq!(
            open_projection_failure(&snapshot).expect("offline").0.code,
            ErrorCode::Unavailable
        );

        snapshot.availability = ConversationAvailability::Live;
        snapshot.history.window_capped = true;
        assert!(
            initial_history_settled(&snapshot),
            "a capped window is a settled first projection, not a pending load"
        );
        assert!(
            open_projection_failure(&snapshot).is_none(),
            "a ready live capped snapshot is a successful open like the mobile projection"
        );

        // A live but still-loading first history page is a bounded wait that
        // elapsed, not Host/transport unavailability: scripts must see the
        // timeout band (7) instead of retargeting an otherwise healthy Host.
        snapshot.history.window_capped = false;
        snapshot.history.loading = true;
        assert_eq!(
            open_projection_failure(&snapshot)
                .expect("history pending")
                .0
                .code,
            ErrorCode::Timeout
        );
        snapshot.history.loading = false;

        snapshot.error = Some(AppError::new(ErrorCode::Unavailable));
        assert_eq!(
            open_projection_failure(&snapshot)
                .expect("ready error")
                .0
                .code,
            ErrorCode::Unavailable
        );
    }

    #[tokio::test]
    async fn open_send_and_models_journeys_drive_the_controller() {
        let command = command();
        let mut output = Vec::new();
        let open = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Open {
                session: "session-idle".to_owned(),
            },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(open.exit, 0);
        let data = open.data.expect("data");
        assert_eq!(data["snapshot"]["store"], "conversation");

        let send = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Send {
                text: "hello".to_owned(),
                delivery: Some(Delivery::EnqueueAfterRun),
            },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(send.exit, 0);
        let data = send.data.expect("data");
        assert!(data["snapshot"]["state"]["timeline"]
            .as_array()
            .is_some_and(|items| !items.is_empty()));

        let models = run_scenario(
            "management.model-picker",
            &AppCommand::Models,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(models.exit, 0);
        let data = models.data.expect("data");
        assert_eq!(
            data["snapshot"]["state"]["picker"]["effective"]["effort_name"],
            "High"
        );
    }

    #[tokio::test]
    async fn unknown_scenario_and_empty_send_are_reported_with_stable_codes() {
        let mut output = Vec::new();
        let unknown = run_scenario(
            "nope",
            &AppCommand::Snapshot {
                store: AppStore::All,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(unknown.exit, 9);
        assert_eq!(unknown.error.expect("error").code, "unknown_scenario");

        let empty = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Send {
                text: "   ".to_owned(),
                delivery: None,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(empty.exit, 2);
        assert_eq!(empty.error.expect("error").code, "invalid_argument");
    }

    #[tokio::test]
    async fn watch_streams_ndjson_events() {
        let command = command();
        let mut output = Vec::new();
        let outcome = run_scenario(
            "conversation.running-tools",
            &AppCommand::Watch { seconds: 0.2 },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        let events = data["events"].as_u64().expect("events");
        assert!(
            events > 0,
            "a running scenario must stream at least its establishing snapshot: {data}"
        );
        // The stream itself is NDJSON on the command output, independent of the
        // final CLI envelope.
        let parsed = watch_ndjson(&output);
        assert_eq!(parsed.len() as u64, events, "one NDJSON line per event");
        for event in &parsed {
            assert!(
                matches!(event["channel"].as_str(), Some("snapshot" | "delta")),
                "every line is one AppEvent: {event}"
            );
        }
        // The establishing projection covers every store the scenario seeds,
        // not merely a transient Shell loader state.
        let stores: Vec<&str> = parsed
            .iter()
            .filter(|event| event["channel"] == "snapshot")
            .filter_map(|event| event["store"].as_str())
            .collect();
        assert_eq!(
            stores,
            [
                "shell",
                "session_list",
                "conversation",
                "session_management"
            ],
            "the running scenario establishes its seeded stores in canonical order"
        );
        let shell = establishing_snapshot(&parsed, "shell");
        assert_eq!(shell["state"]["auth"], "paired");
        assert_eq!(
            shell["state"]["loading"], false,
            "the seeded shell is already loaded; a transient loader must not be the stream"
        );
        let conversation = establishing_snapshot(&parsed, "conversation");
        assert_eq!(
            conversation["state"]["session"]["session_id"],
            "session-running"
        );
        assert_eq!(
            conversation["state"]["timeline"].as_array().map(Vec::len),
            Some(2),
            "the seeded conversation timeline reaches the stream"
        );
        assert_eq!(conversation["state"]["status"], "ready");
        let list = establishing_snapshot(&parsed, "session_list");
        assert_eq!(
            list["state"]["rows"].as_array().map(Vec::len),
            Some(1),
            "the seeded session switcher reaches the stream"
        );
    }

    // A scenario with no live activity still publishes its establishing
    // projection once, so the stream is honest instead of silently empty.
    #[tokio::test]
    async fn watch_reports_the_establishing_snapshot_for_a_static_scenario() {
        let command = command();
        let mut output = Vec::new();
        let outcome = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Watch { seconds: 0.2 },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        let data = outcome.data.expect("data");
        let events = data["events"].as_u64().expect("events");
        assert!(events > 0, "the establishing snapshot is streamed: {data}");
        let parsed = watch_ndjson(&output);
        assert_eq!(parsed.len() as u64, events, "one NDJSON line per event");
        let stores: Vec<&str> = parsed
            .iter()
            .filter(|event| event["channel"] == "snapshot")
            .filter_map(|event| event["store"].as_str())
            .collect();
        assert_eq!(
            stores,
            [
                "shell",
                "session_list",
                "conversation",
                "session_management"
            ],
            "the static scenario's establishing projection is complete"
        );

        // The seeded conversation, approval and question projections reach the
        // stream with their real content, not just a Shell loading transition.
        let conversation = establishing_snapshot(&parsed, "conversation");
        let state = &conversation["state"];
        assert_eq!(state["session"]["session_id"], "session-idle");
        assert_eq!(state["status"], "ready");
        let timeline = state["timeline"].as_array().expect("timeline");
        assert_eq!(timeline.len(), 2, "both seeded messages are present");
        assert_eq!(timeline[0]["role"], "user");
        assert_eq!(timeline[1]["role"], "assistant");
        let approvals = state["approvals"].as_array().expect("approvals");
        assert_eq!(
            approvals.len(),
            1,
            "the seeded approval is pending: {approvals:?}"
        );
        assert_eq!(approvals[0]["approval_id"], "approval-1");
        assert_eq!(approvals[0]["state"], "APPROVAL_STATE_PENDING");
        assert_eq!(approvals[0]["actionable"], true);
        let batches = state["questions"]["batches"]
            .as_array()
            .expect("question batches");
        assert_eq!(batches.len(), 1, "the seeded question batch is pending");
        assert_eq!(batches[0]["batch_id"], "batch-1");
        assert_eq!(batches[0]["phase"], "QUESTION_OPEN");
        assert_eq!(batches[0]["questions"][0]["question"], "Continue?");

        let list = establishing_snapshot(&parsed, "session_list");
        let rows = list["state"]["rows"].as_array().expect("session rows");
        assert_eq!(
            rows.len(),
            2,
            "both seeded sessions reach the switcher stream"
        );
        assert!(rows.iter().any(|row| row["title"] == "Release checklist"));
        assert!(rows.iter().any(|row| row["title"] == "Investigate flake"));

        let shell = establishing_snapshot(&parsed, "shell");
        assert_eq!(shell["state"]["auth"], "paired");
        assert_eq!(
            shell["state"]["loading"], false,
            "a static scenario must not stream a transient loading shell"
        );
        assert!(
            parsed
                .iter()
                .all(|event| { event["store"] != "shell" || event["state"]["loading"] != true }),
            "no event may report the shell as loading: {parsed:?}"
        );
    }

    // A live one-shot controller starts cold: without an explicit establishing
    // action it emits nothing and `app watch` used to exit 0 with `events: 0`.
    // Watch must bootstrap the real controller so the NDJSON stream carries the
    // cache-first shell projection (or fail with a typed error).
    #[tokio::test]
    async fn watch_live_publishes_the_bootstrap_projection_instead_of_a_silent_empty_stream() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data_dir = dir.path().join("state");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let config_path = dir.path().join("client.toml");
        let config = whalerein_core::api::ClientConfig::new(
            whalerein_core::api::ClientService::Standalone,
            &data_dir,
        );
        whalerein_core::api::Core::write_config(&config_path, &config).expect("config");
        let core = whalerein_core::api::Core::open(
            &config_path,
            std::sync::Arc::new(whalerein_core::api::MemorySecretStore::new()),
        )
        .expect("core");
        let mut output = Vec::new();
        let outcome = run_live(
            &core,
            None,
            &AppCommand::Watch { seconds: 0.2 },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(
            outcome.exit, 0,
            "a valid live profile must stream its bootstrap or fail explicitly: {:?}",
            outcome.error
        );
        let data = outcome.data.expect("data");
        assert_eq!(data["scenario"], Value::Null);
        let events = data["events"].as_u64().expect("events");
        assert!(
            events > 0,
            "live watch must publish the bootstrap projection instead of events: 0: {data}"
        );
        let parsed = watch_ndjson(&output);
        assert_eq!(parsed.len() as u64, events, "one NDJSON line per event");
        let shell = establishing_snapshot(&parsed, "shell");
        assert_eq!(shell["state"]["loading"], false);
        assert_eq!(
            shell["state"]["auth"], "signed_out",
            "the cache-first bootstrap projection reaches the live stream"
        );
    }

    #[tokio::test]
    async fn sessions_refresh_and_answers_are_dispatchable() {
        let command = command();
        let mut output = Vec::new();
        let sessions = run_scenario(
            "sessions.multi-workspace",
            &AppCommand::Sessions,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(sessions.exit, 0);
        assert!(sessions.data.expect("data")["snapshot"]["state"]["rows"]
            .as_array()
            .is_some_and(|rows| rows.len() == 3));

        let refresh = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Refresh,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(refresh.exit, 0);
        assert_eq!(
            refresh.data.expect("data")["snapshot"]["state"]["auth"],
            "paired"
        );

        let answer = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Answer {
                batch_id: "batch-1".to_owned(),
                answers: vec!["q1=Yes".to_owned()],
            },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(answer.exit, 0);

        let approve = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Approve {
                approval_id: "approval-1".to_owned(),
            },
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(approve.exit, 0);
    }

    #[test]
    fn remote_browser_store_is_selectable_from_the_cli() {
        use clap::Parser as _;
        let parsed = crate::cli::Cli::try_parse_from([
            "whalerein",
            "app",
            "snapshot",
            "--store",
            "remote-browser",
        ]);
        assert!(parsed.is_ok(), "remote-browser store rejected: {parsed:?}");
    }

    #[tokio::test]
    async fn every_store_scope_is_rendered() {
        for (store, label) in [
            (AppStore::Shell, "shell"),
            (AppStore::Sessions, "session_list"),
            (AppStore::Conversation, "conversation"),
            (AppStore::Management, "session_management"),
            (AppStore::Attachments, "attachments"),
            (AppStore::Diagnostics, "diagnostics"),
            (AppStore::RemoteBrowser, "remote_browser"),
        ] {
            let mut output = Vec::new();
            let outcome = run_scenario(
                "conversation.idle-ready",
                &AppCommand::Snapshot { store },
                &command(),
                false,
                &mut output,
            )
            .await;
            assert_eq!(outcome.exit, 0, "{label}");
            assert_eq!(outcome.data.expect("data")["snapshot"]["store"], label);
            assert!(!outcome.human.is_empty(), "{label}");
        }
    }

    #[test]
    fn attachment_snapshot_json_carries_the_stable_cache_identity() {
        use whalerein_core::app_state::{
            AttachmentTransfer, AttachmentsSnapshot, BlockPayload, ConversationSnapshot, ItemRole,
            SessionRef, StoreSnapshot, TimelineBlock, TimelineItem, TransferDirection,
            TransferOrigin, TransferState,
        };
        let session = SessionRef::new("host-json", "session-json");
        let transfer = AttachmentTransfer {
            attachment_ref: "ref-json".into(),
            cache_key: "a".repeat(64),
            origin: TransferOrigin::Auto,
            session: session.clone(),
            direction: TransferDirection::Download,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            state: TransferState::Completed,
            received: 42,
            total: 42,
            local_path: Some("/cache/aaaa.png".into()),
            verified: true,
            result: None,
            error: None,
            export: None,
            generation: 3,
        };
        let payload = snapshot_data(&StoreSnapshot::Attachments(AttachmentsSnapshot {
            revision: 4,
            transfers: vec![transfer],
            descriptors: Vec::new(),
        }));
        let transfer = &payload["snapshot"]["state"]["transfers"][0];
        assert_eq!(transfer["cache_key"], "a".repeat(64));
        assert_eq!(transfer["origin"], "auto");
        assert_eq!(transfer["local_path"], "/cache/aaaa.png");
        assert_eq!(transfer["state"], "completed");

        // A cached conversation block projects the same identity, plus the
        // intrinsic pixel size the inline renderer needs to lock its frame.
        let block = TimelineBlock {
            block_id: "attachment-0".into(),
            streaming: false,
            payload: BlockPayload::Attachment {
                media_type: "image/png".into(),
                name: "shot.png".into(),
                size: 42,
                available: true,
                reference: "ref-json".into(),
                cache_key: "b".repeat(64),
                width: 300,
                height: 200,
                local_path: Some("/cache/bbbb.png".into()),
            },
        };
        let item = TimelineItem {
            item_id: "m1".into(),
            role: ItemRole::Assistant,
            state: ItemState::Committed,
            blocks: vec![block],
            authored_at_unix_ms: 1,
            attempt_id: None,
            client_id: None,
            operation_id: None,
            turn_duration_ms: None,
            is_work_only: false,
        };
        let conversation = ConversationSnapshot {
            timeline: vec![item],
            ..ConversationSnapshot::default()
        };
        let payload = snapshot_data(&StoreSnapshot::Conversation(conversation));
        let block = &payload["snapshot"]["state"]["timeline"][0]["blocks"][0]["payload"];
        assert_eq!(block["cache_key"], "b".repeat(64));
        assert_eq!(block["width"], 300);
        assert_eq!(block["height"], 200);
        assert_eq!(block["local_path"], "/cache/bbbb.png");
    }

    #[tokio::test]
    async fn a_live_controller_reads_an_unpaired_core() {
        let dir = tempfile::tempdir().expect("temp dir");
        let data_dir = dir.path().join("state");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let config_path = dir.path().join("client.toml");
        let config = whalerein_core::api::ClientConfig::new(
            whalerein_core::api::ClientService::Standalone,
            &data_dir,
        );
        whalerein_core::api::Core::write_config(&config_path, &config).expect("config");
        let core = whalerein_core::api::Core::open(
            &config_path,
            std::sync::Arc::new(whalerein_core::api::MemorySecretStore::new()),
        )
        .expect("core");
        let mut output = Vec::new();
        let outcome = run_live(
            &core,
            None,
            &AppCommand::Snapshot {
                store: AppStore::Shell,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0);
        assert_eq!(
            outcome.data.expect("data")["snapshot"]["state"]["auth"],
            "unknown"
        );
        let refresh = run_live(
            &core,
            None,
            &AppCommand::Refresh,
            &command(),
            false,
            &mut output,
        )
        .await;
        assert_eq!(refresh.exit, 0);
        assert!(refresh.human.contains("auth:"));
        assert_eq!(
            refresh.data.expect("data")["snapshot"]["state"]["auth"],
            "signed_out"
        );
        let sessions = run_live(
            &core,
            None,
            &AppCommand::Sessions,
            &command(),
            false,
            &mut output,
        )
        .await;
        assert_ne!(sessions.exit, 0);
        let models = run_live(
            &core,
            None,
            &AppCommand::Models,
            &command(),
            false,
            &mut output,
        )
        .await;
        assert_ne!(models.exit, 0);
        let open = run_live(
            &core,
            None,
            &AppCommand::Open {
                session: "missing".to_owned(),
            },
            &command(),
            false,
            &mut output,
        )
        .await;
        assert_ne!(open.exit, 0);
    }

    #[tokio::test]
    async fn watch_without_json_prints_human_lines_and_send_defaults() {
        let mut output = Vec::new();
        let watch = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Watch { seconds: 0.1 },
            &command(),
            false,
            &mut output,
        )
        .await;
        assert_eq!(watch.exit, 0);
        let send = run_scenario(
            "conversation.idle-ready",
            &AppCommand::Send {
                text: "no explicit delivery".to_owned(),
                delivery: None,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(send.exit, 0);
        assert_eq!(
            send.data.expect("data")["snapshot"]["state"]["command"]["delivery"],
            "send"
        );
        let running_send = run_scenario(
            "conversation.running-tools",
            &AppCommand::Send {
                text: "no explicit delivery while running".to_owned(),
                delivery: None,
            },
            &command(),
            true,
            &mut output,
        )
        .await;
        assert_eq!(running_send.exit, 0);
        assert_eq!(
            running_send.data.expect("data")["snapshot"]["state"]["command"]["delivery"],
            "queue"
        );
    }

    #[test]
    fn every_timeline_state_has_a_human_label() {
        let item = |state| TimelineItem {
            item_id: "item".to_owned(),
            role: whalerein_core::app_state::ItemRole::Assistant,
            state,
            blocks: Vec::new(),
            authored_at_unix_ms: 0,
            attempt_id: None,
            client_id: None,
            operation_id: None,
            turn_duration_ms: None,
            is_work_only: false,
        };
        assert_eq!(item_state_label(&item(ItemState::Committed)), "committed");
        assert_eq!(item_state_label(&item(ItemState::Pending)), "pending");
        assert_eq!(item_state_label(&item(ItemState::Failed)), "failed");
        assert_eq!(
            item_state_label(&item(ItemState::Interrupted)),
            "interrupted"
        );
        assert_eq!(item_state_label(&item(ItemState::Uncertain)), "uncertain");
    }

    #[test]
    fn events_render_for_both_channels() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let snapshot = controller.snapshot(StoreScope::Shell);
        let text = render_event(&AppEvent::Snapshot(snapshot));
        assert!(text.starts_with("[snapshot]"));
        let text = render_event(&AppEvent::Delta(
            whalerein_core::app_state::LiveDelta::Notice {
                session: None,
                code: "live_reset".to_owned(),
            },
        ));
        assert!(text.starts_with("[delta]"));
    }

    #[test]
    fn every_scope_and_failure_code_is_mapped() {
        for store in [
            AppStore::All,
            AppStore::Shell,
            AppStore::Sessions,
            AppStore::Conversation,
            AppStore::Management,
            AppStore::Attachments,
            AppStore::Diagnostics,
        ] {
            let _ = scope(store);
        }
        for code in [
            ErrorCode::InvalidInput,
            ErrorCode::NotFound,
            ErrorCode::Unauthorized,
            ErrorCode::AuthenticationRequired,
            ErrorCode::AuthorizationExpired,
            ErrorCode::Revoked,
            ErrorCode::QuotaExhausted,
            ErrorCode::DeviceQuotaExceeded,
            ErrorCode::RemovalReviewRequired,
            ErrorCode::HostOffline,
            ErrorCode::HostRejected,
            ErrorCode::Timeout,
            ErrorCode::UnknownResult,
            ErrorCode::Conflict,
            ErrorCode::Unsupported,
            ErrorCode::ProtocolIncompatible,
            ErrorCode::SelectionRequired,
            ErrorCode::InstanceUnavailable,
            ErrorCode::ApprovalDigestMismatch,
            ErrorCode::Cancelled,
            ErrorCode::NotPaired,
            ErrorCode::ChannelMismatch,
            ErrorCode::PayloadTooLarge,
            ErrorCode::RateLimited,
            ErrorCode::Unavailable,
            ErrorCode::Internal,
            ErrorCode::StaleCatalog,
            ErrorCode::NotOpen,
            ErrorCode::UnknownScenario,
            ErrorCode::TlsUntrusted,
            ErrorCode::LocalNetworkDenied,
            ErrorCode::ServerMismatch,
            ErrorCode::InvitationExpired,
            ErrorCode::InvitationInvalid,
            ErrorCode::InsecureDowngrade,
            ErrorCode::Other,
        ] {
            assert!(exit_code(code) >= 1, "{code:?}");
        }
        assert_eq!(
            delivery_choice(Delivery::EnqueueAfterRun),
            AppDeliveryChoice::Queue
        );
        assert!(parse_answers(&["q1=".to_owned()]).is_ok());
    }

    #[test]
    fn failure_exit_codes_match_the_wire_and_core_tables() {
        // Wire tokens keep `proto/v1/WIRE.md` and `proto/v1/error_codes.json`;
        // local tokens keep the Core CLI exit for the same failure.
        for (code, expected) in [
            (ErrorCode::InvalidInput, 2),
            (ErrorCode::SelectionRequired, 2),
            (ErrorCode::Cancelled, 2),
            (ErrorCode::NotFound, 3),
            (ErrorCode::Unauthorized, 4),
            (ErrorCode::AuthenticationRequired, 4),
            (ErrorCode::AuthorizationExpired, 4),
            (ErrorCode::Revoked, 4),
            (ErrorCode::NotPaired, 4),
            (ErrorCode::HostOffline, 5),
            (ErrorCode::Unavailable, 5),
            (ErrorCode::PayloadTooLarge, 5),
            (ErrorCode::QuotaExhausted, 8),
            (ErrorCode::DeviceQuotaExceeded, 8),
            (ErrorCode::RemovalReviewRequired, 8),
            (ErrorCode::InstanceUnavailable, 8),
            (ErrorCode::ApprovalDigestMismatch, 8),
            (ErrorCode::ChannelMismatch, 8),
            (ErrorCode::RateLimited, 8),
            (ErrorCode::HostRejected, 6),
            (ErrorCode::Timeout, 7),
            (ErrorCode::UnknownResult, 7),
            (ErrorCode::Conflict, 8),
            (ErrorCode::Unsupported, 9),
            (ErrorCode::ProtocolIncompatible, 9),
            (ErrorCode::Internal, 1),
            (ErrorCode::Other, 1),
            (ErrorCode::StaleCatalog, 2),
            (ErrorCode::NotOpen, 2),
            (ErrorCode::UnknownScenario, 9),
            (ErrorCode::TlsUntrusted, 5),
            (ErrorCode::LocalNetworkDenied, 5),
            (ErrorCode::ServerMismatch, 4),
            (ErrorCode::InvitationExpired, 7),
            (ErrorCode::InvitationInvalid, 2),
            (ErrorCode::InsecureDowngrade, 2),
        ] {
            assert_eq!(exit_code(code), expected, "{code:?}");
        }
    }

    #[test]
    fn scopes_and_answers_parse_defensively() {
        assert_eq!(scope(AppStore::All), StoreScope::All);
        assert_eq!(scope(AppStore::Sessions), StoreScope::SessionList);
        assert_eq!(scope(AppStore::Management), StoreScope::SessionManagement);
        assert_eq!(
            parse_answers(&["q1=A,B".to_owned()]).expect("answers")[0].selected,
            vec!["A".to_owned(), "B".to_owned()]
        );
        assert!(parse_answers(&["missing".to_owned()]).is_err());
        assert!(parse_answers(&["=A".to_owned()]).is_err());
        assert_eq!(exit_code(ErrorCode::NotOpen), 2);
        assert_eq!(exit_code(ErrorCode::HostOffline), 5);
        assert_eq!(exit_code(ErrorCode::Unsupported), 9);
        assert_eq!(exit_code(ErrorCode::Internal), 1);
        assert_eq!(
            delivery_choice(Delivery::StartIfIdle),
            AppDeliveryChoice::Send
        );
        assert_eq!(delivery_choice(Delivery::Steer), AppDeliveryChoice::Steer);
    }

    #[tokio::test]
    async fn extended_headless_commands_drive_the_controller() {
        let controller = AppController::for_scenario("conversation.idle-ready").expect("scenario");
        let host = "host-local";
        let mut sink = Vec::new();

        let open = AppCommand::Open {
            session: "session-idle".to_owned(),
        };
        let opened = execute(
            &controller,
            host,
            &open,
            &Command::App {
                scenario: None,
                action: open.clone(),
            },
            true,
            &mut sink,
        )
        .await;
        assert_eq!(opened.exit, 0);

        let models = AppCommand::Models;
        let catalog = execute(
            &controller,
            host,
            &models,
            &Command::App {
                scenario: None,
                action: models.clone(),
            },
            true,
            &mut sink,
        )
        .await;
        assert_eq!(catalog.exit, 0);

        let select = AppCommand::SelectModel {
            provider: "deepseek-official".to_owned(),
            model: "deepseek-flash".to_owned(),
            effort: Some("high".to_owned()),
            session: None,
        };
        assert_eq!(select.name(), "app.select-model");
        let _ = execute(
            &controller,
            host,
            &select,
            &Command::App {
                scenario: None,
                action: select.clone(),
            },
            true,
            &mut sink,
        )
        .await;

        let queue = AppCommand::Queue;
        assert_eq!(queue.name(), "app.queue");
        let queued = execute(
            &controller,
            host,
            &queue,
            &Command::App {
                scenario: None,
                action: queue.clone(),
            },
            true,
            &mut sink,
        )
        .await;
        assert_eq!(queued.exit, 0);

        let older = AppCommand::OlderHistory;
        assert_eq!(older.name(), "app.older-history");
        let _ = execute(
            &controller,
            host,
            &older,
            &Command::App {
                scenario: None,
                action: older.clone(),
            },
            true,
            &mut sink,
        )
        .await;

        let interrupt = AppCommand::Interrupt;
        assert_eq!(interrupt.name(), "app.interrupt");
        let _ = execute(
            &controller,
            host,
            &interrupt,
            &Command::App {
                scenario: None,
                action: interrupt.clone(),
            },
            true,
            &mut sink,
        )
        .await;

        let reject = AppCommand::Reject {
            approval_id: "approval-1".to_owned(),
        };
        assert_eq!(reject.name(), "app.reject");
        let rejected = execute(
            &controller,
            host,
            &reject,
            &Command::App {
                scenario: None,
                action: reject.clone(),
            },
            true,
            &mut sink,
        )
        .await;
        assert_eq!(rejected.exit, 0);

        let create = AppCommand::Create {
            cwd: Some("/workspace".to_owned()),
            agent_preset: None,
            instance_id: None,
        };
        assert_eq!(create.name(), "app.create");
        let created = execute(
            &controller,
            host,
            &create,
            &Command::App {
                scenario: None,
                action: create.clone(),
            },
            true,
            &mut sink,
        )
        .await;
        assert_eq!(created.exit, 0);
    }

    #[tokio::test]
    async fn watch_rejects_non_finite_seconds_without_panicking() {
        let mut sink = Vec::new();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let action = AppCommand::Watch { seconds: bad };
            let command = Command::App {
                scenario: Some("conversation.idle-ready".to_owned()),
                action: action.clone(),
            };
            let outcome = run_scenario(
                "conversation.idle-ready",
                &action,
                &command,
                true,
                &mut sink,
            )
            .await;
            assert_eq!(outcome.exit, 2);
            assert_eq!(
                outcome.error.as_ref().map(|err| err.code.as_str()),
                Some("invalid_argument")
            );
        }
    }

    /// Paired live Core over the fake Access/Host used by the CLI journey
    /// tests, for driving `execute` with a gated or wrapped live backend.
    async fn paired_live_core() -> (
        tempfile::TempDir,
        Arc<whalerein_core::api::test_support::FakeAccess>,
        Core,
    ) {
        use whalerein_core::api::test_support::FakeAccess;
        use whalerein_core::api::{
            ClientConfig, ClientService, MemorySecretStore, PairingDecision, SecretStore,
        };

        let directory = tempfile::tempdir().expect("temp dir");
        let config_path = directory.path().join("client.toml");
        let config = ClientConfig::new(ClientService::Standalone, "instance");
        Core::write_config(&config_path, &config).expect("config");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let access = FakeAccess::start().await;
        let core = Core::open(&config_path, secrets.clone()).expect("core");
        core.connect_standalone(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .expect("pair");
        (directory, Arc::new(access), core)
    }

    mod draft_failure {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;

        use whalerein_core::api::*;
        use whalerein_core::app_state::{
            AttachmentRequest, CoreBackend, SessionSubscription, ShellStatus,
        };
        use whalerein_core::history::HistoryPage;

        type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = CoreResult<T>> + Send + 'a>>;

        /// The live backend with an unreadable persisted draft. Every other
        /// call is forwarded unchanged, so a successful open here proves only
        /// the draft load failed.
        pub(super) struct UnreadableDraftBackend {
            inner: Arc<dyn CoreBackend>,
        }

        impl UnreadableDraftBackend {
            pub(super) fn new(inner: Arc<dyn CoreBackend>) -> Self {
                Self { inner }
            }
        }

        impl CoreBackend for UnreadableDraftBackend {
            fn load_draft(&self, _key: &SessionKey) -> BackendFuture<'_, Option<String>> {
                Box::pin(async {
                    Err(CoreError::Internal("synthetic unreadable draft".to_owned()))
                })
            }
            fn load_shell(&self) -> BackendFuture<'_, ShellStatus> {
                self.inner.load_shell()
            }
            fn connect_host(&self, host_id: &str) -> BackendFuture<'_, ConnectionSnapshot> {
                self.inner.connect_host(host_id)
            }
            fn disconnect_host(&self, host_id: &str) {
                self.inner.disconnect_host(host_id)
            }
            fn load_session_page(
                &self,
                request: &SessionListRequest,
            ) -> BackendFuture<'_, SessionList> {
                self.inner.load_session_page(request)
            }
            fn load_session_capabilities(
                &self,
                key: &SessionKey,
            ) -> BackendFuture<'_, Option<SessionCapabilities>> {
                self.inner.load_session_capabilities(key)
            }
            fn load_model_catalog(&self, key: &SessionKey) -> BackendFuture<'_, ModelCatalog> {
                self.inner.load_model_catalog(key)
            }
            fn read_session_model(&self, key: &SessionKey) -> BackendFuture<'_, SessionModel> {
                self.inner.read_session_model(key)
            }
            fn select_session_model(
                &self,
                key: &SessionKey,
                provider: &str,
                model: &str,
                effort: Option<&str>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner
                    .select_session_model(key, provider, model, effort)
            }
            fn create_session(
                &self,
                host_id: &str,
                input: CreateSessionInput,
                instance_id: Option<&str>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.create_session(host_id, input, instance_id)
            }
            fn fork_session(&self, key: &SessionKey) -> BackendFuture<'_, ForkOutcome> {
                self.inner.fork_session(key)
            }
            fn load_history(
                &self,
                key: &SessionKey,
                continuation: Option<String>,
            ) -> BackendFuture<'_, HistoryPage> {
                self.inner.load_history(key, continuation)
            }
            fn send_message(
                &self,
                key: &SessionKey,
                text: &str,
                delivery: DeliveryMode,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.send_message(key, text, delivery)
            }
            fn load_queue(&self, key: &SessionKey) -> BackendFuture<'_, PendingQueue> {
                self.inner.load_queue(key)
            }
            fn mutate_queue(
                &self,
                key: &SessionKey,
                item_id: &str,
                action: PendingQueueAction,
                text: &str,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.mutate_queue(key, item_id, action, text)
            }
            fn interrupt(&self, key: &SessionKey) -> BackendFuture<'_, CommandHandle> {
                self.inner.interrupt(key)
            }
            fn wait_for_quiescence(
                &self,
                key: &SessionKey,
                timeout_ms: u64,
            ) -> BackendFuture<'_, WaitObservation> {
                self.inner.wait_for_quiescence(key, timeout_ms)
            }
            fn resolve_approval(
                &self,
                host_id: &str,
                approval_id: &str,
                approve: bool,
                digest: &[u8],
                version: i64,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner
                    .resolve_approval(host_id, approval_id, approve, digest, version)
            }
            fn answer_questions(
                &self,
                key: &SessionKey,
                batch: &QuestionBatchInfo,
                answers: Vec<QuestionAnswer>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.answer_questions(key, batch, answers)
            }
            fn observe(
                &self,
                key: &SessionKey,
                interests: ObservationInterests,
            ) -> BackendFuture<'_, SessionSubscription> {
                self.inner.observe(key, interests)
            }
            fn load_diagnostics(&self) -> BackendFuture<'_, DiagnosticsSnapshot> {
                self.inner.load_diagnostics()
            }
            fn export_diagnostics(&self, path: &str) -> BackendFuture<'_, ExportManifest> {
                self.inner.export_diagnostics(path)
            }
            fn download_attachment(
                &self,
                request: AttachmentRequest,
                progress: tokio::sync::mpsc::UnboundedSender<DownloadProgress>,
                cancellation: Cancellation,
            ) -> BackendFuture<'_, DownloadOutcome> {
                self.inner
                    .download_attachment(request, progress, cancellation)
            }
        }
    }

    mod model_preload {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;

        use whalerein_core::api::*;
        use whalerein_core::app_state::{
            AttachmentRequest, CoreBackend, SessionSubscription, ShellStatus,
        };
        use whalerein_core::history::HistoryPage;

        type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = CoreResult<T>> + Send + 'a>>;
        type SelectCall = (String, String, String, String, Option<String>);

        /// A selectable catalog containing the exact choice the tests submit.
        fn selectable_catalog() -> ModelCatalog {
            ModelCatalog {
                default_selection: Some(ModelChoice {
                    provider: "openai".into(),
                    model: "gpt-5-mini".into(),
                    effort: Some("low".into()),
                }),
                groups: vec![ModelProvider {
                    id: "openai".into(),
                    name: "OpenAI".into(),
                    models: vec![ModelEntry {
                        id: "gpt-5-mini".into(),
                        name: "GPT-5 mini".into(),
                        efforts: vec![ModelEffort {
                            id: "low".into(),
                            name: "Low".into(),
                        }],
                        default_effort: "low".into(),
                    }],
                }],
                failures: Vec::new(),
                effect_scope: "session".into(),
                complete: true,
            }
        }

        /// The live backend with a scripted session-model catalog that records
        /// the catalog preload and selection calls. Every other call (including
        /// `select_session_model`) is forwarded unchanged to the real Core over
        /// the fake Access/Host, so a successful confirmed selection proves the
        /// backend path was reached.
        pub(super) struct ModelPreloadBackend {
            inner: Arc<dyn CoreBackend>,
            catalog_loads: std::sync::Mutex<Vec<(String, String)>>,
            select_calls: std::sync::Mutex<Vec<SelectCall>>,
        }

        impl ModelPreloadBackend {
            pub(super) fn new(inner: Arc<dyn CoreBackend>) -> Self {
                Self {
                    inner,
                    catalog_loads: std::sync::Mutex::new(Vec::new()),
                    select_calls: std::sync::Mutex::new(Vec::new()),
                }
            }

            pub(super) fn catalog_loads(&self) -> Vec<(String, String)> {
                self.catalog_loads.lock().expect("catalog loads").clone()
            }

            pub(super) fn select_calls(&self) -> Vec<SelectCall> {
                self.select_calls.lock().expect("select calls").clone()
            }
        }

        impl CoreBackend for ModelPreloadBackend {
            fn load_shell(&self) -> BackendFuture<'_, ShellStatus> {
                self.inner.load_shell()
            }
            fn connect_host(&self, host_id: &str) -> BackendFuture<'_, ConnectionSnapshot> {
                self.inner.connect_host(host_id)
            }
            fn disconnect_host(&self, host_id: &str) {
                self.inner.disconnect_host(host_id);
            }
            fn load_session_page(
                &self,
                request: &SessionListRequest,
            ) -> BackendFuture<'_, SessionList> {
                self.inner.load_session_page(request)
            }
            fn load_session_capabilities(
                &self,
                key: &SessionKey,
            ) -> BackendFuture<'_, Option<SessionCapabilities>> {
                self.inner.load_session_capabilities(key)
            }
            fn load_model_catalog(&self, key: &SessionKey) -> BackendFuture<'_, ModelCatalog> {
                self.inner.load_model_catalog(key)
            }
            fn load_session_model_catalog(
                &self,
                key: &SessionKey,
            ) -> BackendFuture<'_, ModelCatalog> {
                let key = key.clone();
                Box::pin(async move {
                    self.catalog_loads
                        .lock()
                        .expect("catalog loads")
                        .push((key.host_id.clone(), key.session_id.clone()));
                    if key.session_id == "missing-session" {
                        return Err(CoreError::NotFound("session not found".to_owned()));
                    }
                    Ok(selectable_catalog())
                })
            }
            fn read_session_model(&self, key: &SessionKey) -> BackendFuture<'_, SessionModel> {
                self.inner.read_session_model(key)
            }
            fn select_session_model(
                &self,
                key: &SessionKey,
                provider: &str,
                model: &str,
                effort: Option<&str>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.select_calls.lock().expect("select calls").push((
                    key.host_id.clone(),
                    key.session_id.clone(),
                    provider.to_owned(),
                    model.to_owned(),
                    effort.map(str::to_owned),
                ));
                self.inner
                    .select_session_model(key, provider, model, effort)
            }
            fn create_session(
                &self,
                host_id: &str,
                input: CreateSessionInput,
                instance_id: Option<&str>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.create_session(host_id, input, instance_id)
            }
            fn fork_session(&self, key: &SessionKey) -> BackendFuture<'_, ForkOutcome> {
                self.inner.fork_session(key)
            }
            fn load_history(
                &self,
                key: &SessionKey,
                continuation: Option<String>,
            ) -> BackendFuture<'_, HistoryPage> {
                self.inner.load_history(key, continuation)
            }
            fn send_message(
                &self,
                key: &SessionKey,
                text: &str,
                delivery: DeliveryMode,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.send_message(key, text, delivery)
            }
            fn load_queue(&self, key: &SessionKey) -> BackendFuture<'_, PendingQueue> {
                self.inner.load_queue(key)
            }
            fn mutate_queue(
                &self,
                key: &SessionKey,
                item_id: &str,
                action: PendingQueueAction,
                text: &str,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.mutate_queue(key, item_id, action, text)
            }
            fn interrupt(&self, key: &SessionKey) -> BackendFuture<'_, CommandHandle> {
                self.inner.interrupt(key)
            }
            fn wait_for_quiescence(
                &self,
                key: &SessionKey,
                timeout_ms: u64,
            ) -> BackendFuture<'_, WaitObservation> {
                self.inner.wait_for_quiescence(key, timeout_ms)
            }
            fn resolve_approval(
                &self,
                host_id: &str,
                approval_id: &str,
                approve: bool,
                digest: &[u8],
                version: i64,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner
                    .resolve_approval(host_id, approval_id, approve, digest, version)
            }
            fn answer_questions(
                &self,
                key: &SessionKey,
                batch: &QuestionBatchInfo,
                answers: Vec<QuestionAnswer>,
            ) -> BackendFuture<'_, CommandHandle> {
                self.inner.answer_questions(key, batch, answers)
            }
            fn observe(
                &self,
                key: &SessionKey,
                interests: ObservationInterests,
            ) -> BackendFuture<'_, SessionSubscription> {
                self.inner.observe(key, interests)
            }
            fn load_diagnostics(&self) -> BackendFuture<'_, DiagnosticsSnapshot> {
                self.inner.load_diagnostics()
            }
            fn export_diagnostics(&self, path: &str) -> BackendFuture<'_, ExportManifest> {
                self.inner.export_diagnostics(path)
            }
            fn download_attachment(
                &self,
                request: AttachmentRequest,
                progress: tokio::sync::mpsc::UnboundedSender<DownloadProgress>,
                cancellation: Cancellation,
            ) -> BackendFuture<'_, DownloadOutcome> {
                self.inner
                    .download_attachment(request, progress, cancellation)
            }
        }
    }

    // BUG-032: a first attach that has not settled by the `app open` deadline
    // must not exit 0 with a partial `loading` projection. The typed timeout
    // (exit 7) keeps the latest projection in `data.snapshot` so scripts can
    // tell an unsettled open apart from an authoritative empty conversation.
    // The explicit budget keeps the deadline contract deterministic and fast;
    // production passes the documented 15 s bound.
    #[tokio::test]
    async fn open_deadline_reports_a_typed_timeout_with_the_unsettled_snapshot() {
        use whalerein_core::api::test_support::HistoryReadGate;

        let (_directory, access, core) = paired_live_core().await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
            entered: entered_tx,
            release: release_rx,
        });
        let controller = AppController::new(live_backend(Arc::new(core)));
        let action = AppCommand::Open {
            session: "session-1".to_owned(),
        };
        let command = Command::App {
            scenario: None,
            action: action.clone(),
        };
        let task = tokio::spawn(async move {
            let mut output = Vec::new();
            let outcome = execute_with_open_budget(
                &controller,
                "host-1",
                &action,
                &command,
                true,
                &mut output,
                Duration::from_millis(150),
            )
            .await;
            (outcome, output)
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("the first history read must reach the Host")
            .expect("gate entered signal");
        let (outcome, output) = task.await.expect("open task");
        assert_eq!(
            outcome.exit, 7,
            "an unsettled open must exit in the timeout band: {outcome:?}"
        );
        let error = outcome.error.as_ref().expect("typed timeout error");
        assert_eq!(error.code, "timeout", "{outcome:?}");
        let data = outcome
            .data
            .as_ref()
            .expect("the unsettled snapshot is preserved as data");
        let state = &data["snapshot"]["state"];
        assert!(
            state["status"] == "loading" || state["history"]["loading"] == true,
            "the returned snapshot must expose the unsettled projection: {data}"
        );
        assert!(
            state["timeline"]
                .as_array()
                .is_some_and(|timeline| timeline.is_empty()),
            "no history page has settled, so no timeline may be fabricated: {data}"
        );
        assert!(
            output.is_empty(),
            "JSON mode emits only the final envelope for app open"
        );
        let _ = release_tx.send(());
    }

    // BUG-031: draft restoration is best effort, like the iOS shell. A live
    // backend whose persisted draft cannot be read must not fail an otherwise
    // healthy open; the conversation still opens ready with no draft.
    #[tokio::test]
    async fn open_keeps_an_unreadable_draft_from_failing_the_conversation() {
        let (_directory, _access, core) = paired_live_core().await;
        let backend: Arc<dyn whalerein_core::app_state::CoreBackend> = Arc::new(
            draft_failure::UnreadableDraftBackend::new(live_backend(Arc::new(core))),
        );
        let controller = AppController::new(backend);
        let action = AppCommand::Open {
            session: "session-1".to_owned(),
        };
        let command = Command::App {
            scenario: None,
            action: action.clone(),
        };
        let mut output = Vec::new();
        let outcome = execute(&controller, "host-1", &action, &command, true, &mut output).await;
        assert_eq!(
            outcome.exit, 0,
            "an unreadable draft must not fail app open: {outcome:?}"
        );
        let data = outcome.data.expect("data");
        let state = &data["snapshot"]["state"];
        assert_eq!(state["status"], "ready", "{data}");
        assert_eq!(state["draft"], Value::Null, "{data}");
        assert!(
            state["timeline"]
                .as_array()
                .is_some_and(|timeline| !timeline.is_empty()),
            "the conversation projection itself must still be complete: {data}"
        );
    }

    // Scenario fixtures seed their composer draft straight into the projection
    // and have no persisted draft store to reload. `app open --scenario` keeps
    // its existing fixture-driven contract: opening re-seeds the scenario's
    // conversation (so the one-shot open projection has no persisted draft),
    // while the seeded draft remains visible to `app snapshot`. The live-only
    // draft restore must not change any of that.
    #[tokio::test]
    async fn scenario_open_keeps_its_fixture_projection_without_a_persisted_draft() {
        let scenario = "picker.draft-mixed-attachments";
        let action = AppCommand::Open {
            session: "session-picker".to_owned(),
        };
        let command = Command::App {
            scenario: Some(scenario.to_owned()),
            action: action.clone(),
        };
        let mut output = Vec::new();
        let outcome = run_scenario(scenario, &action, &command, true, &mut output).await;
        assert_eq!(outcome.exit, 0, "{outcome:?}");
        let data = outcome.data.expect("data");
        let state = &data["snapshot"]["state"];
        assert_eq!(state["status"], "ready", "{data}");
        assert_eq!(state["session"]["session_id"], "session-picker", "{data}");
        assert_eq!(state["draft"], Value::Null, "{data}");
        assert_eq!(
            state["draft_local_uploads"],
            serde_json::json!([]),
            "{data}"
        );
        assert_eq!(state["draft_remote_refs"], serde_json::json!([]), "{data}");

        // The fixture itself still carries the seeded composer state for
        // commands that read the seeded projection directly.
        let snapshot_action = AppCommand::Snapshot {
            store: AppStore::Conversation,
        };
        let snapshot_command = Command::App {
            scenario: Some(scenario.to_owned()),
            action: snapshot_action.clone(),
        };
        let mut snapshot_output = Vec::new();
        let snapshot = run_scenario(
            scenario,
            &snapshot_action,
            &snapshot_command,
            true,
            &mut snapshot_output,
        )
        .await;
        assert_eq!(snapshot.exit, 0, "{snapshot:?}");
        let snapshot_data = snapshot.data.expect("snapshot data");
        let seeded = &snapshot_data["snapshot"]["state"];
        assert_eq!(
            seeded["draft"], "/review Please check the attached logs",
            "the fixture's seeded draft is unchanged: {snapshot_data}"
        );
        assert_eq!(
            seeded["draft_local_uploads"].as_array().map(Vec::len),
            Some(2),
            "{snapshot_data}"
        );
        assert_eq!(
            seeded["draft_remote_refs"].as_array().map(Vec::len),
            Some(1),
            "{snapshot_data}"
        );
    }

    // `app select-model --session <id>` must preload the target
    // session's model catalog before dispatching SelectModelAt. A fresh
    // one-shot controller has no inspection catalog, so selecting at a
    // non-active or unopened session used to fail `stale_catalog` (exit 2)
    // before reaching the Host.

    fn select_model_command(scenario: Option<&str>, action: &AppCommand) -> Command {
        Command::App {
            scenario: scenario.map(str::to_owned),
            action: action.clone(),
        }
    }

    #[tokio::test]
    async fn bp075_select_model_with_session_preloads_catalog_for_non_active_session() {
        let action = AppCommand::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5-mini".to_owned(),
            effort: None,
            session: Some("session-activity-other".to_owned()),
        };
        let command = select_model_command(Some("activity.multi-session"), &action);
        let mut output = Vec::new();
        let outcome = run_scenario(
            "activity.multi-session",
            &action,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(
            outcome.exit, 0,
            "select-model --session must preload the target catalog instead of failing stale_catalog: {outcome:?}"
        );
        assert!(outcome.error.is_none(), "{outcome:?}");
        let data = outcome.data.expect("data");
        assert_eq!(data["schema"], "whalerein/app-state/v1");
        assert_eq!(data["snapshot"]["store"], "session_management");
        let state = &data["snapshot"]["state"];
        let inspection = &state["inspection"];
        assert_eq!(inspection["session"]["host_id"], "host-local", "{data}");
        assert_eq!(
            inspection["session"]["session_id"], "session-activity-other",
            "the targeted session, not the open conversation, owns the inspection projection: {data}"
        );
        assert_eq!(inspection["catalog_status"], "ready", "{data}");
        assert_eq!(inspection["selection"]["status"], "confirmed", "{data}");
        assert_eq!(inspection["selection"]["selected"]["provider"], "openai");
        assert_eq!(inspection["selection"]["selected"]["model"], "gpt-5-mini");
        assert_eq!(
            inspection["session_model"]["next"]["model"], "gpt-5-mini",
            "the confirmed target model is reflected on the inspected session: {data}"
        );
        // The open conversation's own model selection was not the target.
        assert!(
            state["selection"]["status"] != "confirmed",
            "targeting another session must not confirm the active conversation's selection: {data}"
        );
    }

    #[tokio::test]
    async fn bp075_select_model_with_session_targets_unopened_session_in_fresh_controller() {
        let action = AppCommand::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5-mini".to_owned(),
            effort: None,
            session: Some("session-a".to_owned()),
        };
        let command = select_model_command(Some("sessions.multi-workspace"), &action);
        let mut output = Vec::new();
        let outcome = run_scenario(
            "sessions.multi-workspace",
            &action,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(
            outcome.exit, 0,
            "a scenario with no open conversation mirrors a fresh live one-shot controller: {outcome:?}"
        );
        assert!(outcome.error.is_none(), "{outcome:?}");
        let data = outcome.data.expect("data");
        let inspection = &data["snapshot"]["state"]["inspection"];
        assert_eq!(inspection["session"]["host_id"], "host-local");
        assert_eq!(inspection["session"]["session_id"], "session-a");
        assert_eq!(inspection["selection"]["status"], "confirmed", "{data}");
        assert_eq!(inspection["selection"]["selected"]["model"], "gpt-5-mini");
        assert_eq!(
            inspection["session_model"]["next"]["model"], "gpt-5-mini",
            "{data}"
        );
    }

    #[tokio::test]
    async fn bp075_select_model_with_session_targeting_the_open_conversation_still_works() {
        let action = AppCommand::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5-mini".to_owned(),
            effort: None,
            session: Some("session-activity".to_owned()),
        };
        let command = select_model_command(Some("activity.multi-session"), &action);
        let mut output = Vec::new();
        let outcome = run_scenario(
            "activity.multi-session",
            &action,
            &command,
            true,
            &mut output,
        )
        .await;
        assert_eq!(outcome.exit, 0, "{outcome:?}");
        let data = outcome.data.expect("data");
        let state = &data["snapshot"]["state"];
        assert_eq!(state["session"]["session_id"], "session-activity", "{data}");
        assert_eq!(state["selection"]["status"], "confirmed", "{data}");
        assert_eq!(state["selection"]["selected"]["model"], "gpt-5-mini");
        assert_eq!(
            state["session_model"]["next"]["model"], "gpt-5-mini",
            "targeting the open conversation keeps using the active selection slot: {data}"
        );
    }

    #[tokio::test]
    async fn bp075_live_select_model_with_session_reaches_backend_and_keeps_output_contract() {
        let (_directory, _access, core) = paired_live_core().await;
        let backend = Arc::new(model_preload::ModelPreloadBackend::new(live_backend(
            Arc::new(core),
        )));
        let controller = AppController::new(backend.clone());
        let action = AppCommand::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5-mini".to_owned(),
            effort: Some("low".to_owned()),
            session: Some("session-1".to_owned()),
        };
        let command = select_model_command(None, &action);
        let mut output = Vec::new();
        let outcome = execute(&controller, "host-1", &action, &command, true, &mut output).await;
        assert_eq!(
            outcome.exit, 0,
            "a fresh live one-shot controller must select at --session after preloading its catalog: {outcome:?}"
        );
        assert!(outcome.error.is_none(), "{outcome:?}");
        assert!(output.is_empty(), "JSON mode emits only the final envelope");
        let data = outcome.data.expect("data");
        assert_eq!(
            data["schema"], "whalerein/app-state/v1",
            "the success envelope is unchanged"
        );
        assert_eq!(data["snapshot"]["store"], "session_management");
        let state = &data["snapshot"]["state"];
        let inspection = &state["inspection"];
        assert_eq!(inspection["session"]["host_id"], "host-1", "{data}");
        assert_eq!(inspection["session"]["session_id"], "session-1", "{data}");
        assert_eq!(
            inspection["catalog"]["providers"][0]["id"], "openai",
            "the preloaded catalog reached the inspection projection: {data}"
        );
        assert_eq!(inspection["selection"]["status"], "confirmed", "{data}");
        assert_eq!(inspection["selection"]["selected"]["provider"], "openai");
        assert_eq!(inspection["selection"]["selected"]["model"], "gpt-5-mini");
        // The live FakeAccess receipt (not a scenario fixture) proves the
        // SelectSessionModel request reached the real backend path.
        assert_eq!(
            inspection["selection"]["effect_scope"], "session_and_source_default_attempt",
            "{data}"
        );
        assert_eq!(
            inspection["selection"]["default_persistence"], "unconfirmed",
            "{data}"
        );
        assert_eq!(
            inspection["session_model"]["next"]["model"], "gpt-5-mini",
            "{data}"
        );
        assert_eq!(
            backend.catalog_loads(),
            vec![("host-1".to_owned(), "session-1".to_owned())],
            "inspection catalog preload for the targeted session"
        );
        assert_eq!(
            backend.select_calls(),
            vec![(
                "host-1".to_owned(),
                "session-1".to_owned(),
                "openai".to_owned(),
                "gpt-5-mini".to_owned(),
                Some("low".to_owned())
            )],
            "SelectModelAt must reach the backend exactly once with the targeted session"
        );
    }

    #[tokio::test]
    async fn bp075_live_select_model_unknown_session_reports_not_found_not_stale_catalog() {
        let (_directory, _access, core) = paired_live_core().await;
        let backend = Arc::new(model_preload::ModelPreloadBackend::new(live_backend(
            Arc::new(core),
        )));
        let controller = AppController::new(backend.clone());
        let action = AppCommand::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5-mini".to_owned(),
            effort: None,
            session: Some("missing-session".to_owned()),
        };
        let command = select_model_command(None, &action);
        let mut output = Vec::new();
        let outcome = execute(&controller, "host-1", &action, &command, true, &mut output).await;
        assert_eq!(
            outcome.exit, 3,
            "an unknown target session must fail with the catalog load's not_found (exit 3), not stale_catalog: {outcome:?}"
        );
        let error = outcome.error.as_ref().expect("typed failure");
        assert_eq!(error.code, "not_found", "{outcome:?}");
        assert_ne!(error.code, "stale_catalog");
        assert_eq!(
            backend.catalog_loads(),
            vec![("host-1".to_owned(), "missing-session".to_owned())],
            "the CLI preloads the targeted session's catalog and surfaces its error"
        );
        assert!(
            backend.select_calls().is_empty(),
            "no model selection may be submitted for an unknown session"
        );
    }

    #[tokio::test]
    async fn bug48_watch_exits_promptly_on_closed_pipe_and_fails_on_write_error() {
        struct ClosedPipe;
        impl std::io::Write for ClosedPipe {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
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
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("disk full"))
            }
        }

        let cmd = command();
        let closed = tokio::time::timeout(
            Duration::from_secs(1),
            run_scenario(
                "conversation.idle-ready",
                &AppCommand::Watch { seconds: 30.0 },
                &cmd,
                true,
                &mut ClosedPipe,
            ),
        )
        .await
        .expect("app watch must stop promptly on BrokenPipe instead of hanging until --seconds");
        assert_eq!(closed.exit, 0, "{closed:?}");
        assert_eq!(
            closed.data.as_ref().expect("data")["closed"],
            true,
            "{closed:?}"
        );

        let failed = tokio::time::timeout(
            Duration::from_secs(1),
            run_scenario(
                "conversation.idle-ready",
                &AppCommand::Watch { seconds: 30.0 },
                &cmd,
                true,
                &mut FailingSink,
            ),
        )
        .await
        .expect("app watch must stop promptly on write error instead of hanging until --seconds");
        assert_eq!(failed.exit, 1, "{failed:?}");
        assert_eq!(
            failed.error.as_ref().expect("error").code,
            "internal",
            "{failed:?}"
        );
    }
}
