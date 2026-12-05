//! Command execution. All protocol behavior lives in `whalerein-core`.

use std::io::{IsTerminal, Read};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
#[cfg(any(test, feature = "bench"))]
use whalerein_core::api::bench::{
    BenchContext, BenchEvent, CliRequestStage, CommandOutcome, Producer, RequestKind,
};
#[cfg(test)]
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::{
    AttachmentLimits, AttachmentReference, Cancellation, ClientService, CreateSessionInput,
    DiagnosticContext, DiagnosticExportMode, DiagnosticExportTarget, DownloadRequest, InputKind,
    ObservationInterests, PairingDecision, PairingPrompt, PendingQueueAction, SecretStore,
    SendFollowUp, SendReply, SessionEventPayload, SessionKey, SessionModel, WaitReason,
};
use whalerein_core::conversation::ViewUpdate;
use whalerein_core::history::{HistoryPageRequest, MessageReference};
use whalerein_core::{Core, CoreError};

use crate::cli::{Cli, Command, ModelAction, QueueCommand};
use crate::diagnostics::CliDiagnosticSink;
use crate::output::{
    approval_data, command_data, core_error_outcome, download_data, history_message_data,
    history_page_data, host_connection_data, hosts_data, is_tail_output, lifecycle_error_code,
    lifecycle_exit_code, manifest_data, message_json, render_agent, render_agents, render_approval,
    render_approvals, render_command, render_download, render_history_message, render_history_page,
    render_host_status, render_hosts, render_lifecycle_outcome, render_manifest, render_models,
    render_pair, render_pairing_history, render_questions, render_queue, render_session_model,
    render_sessions, render_snapshot, retain_visible_sessions, sanitize_field, sessions_data,
    shell_quote, snapshot_data, tail_event_json, CliError, CliOutcome, DownloadProgressRenderer,
    TailRenderer,
};

const DEFAULT_TAIL_TIMEOUT: Duration = Duration::from_secs(15);

/// Default total `wait` deadline. It starts before key resolution so
/// authorized-Host discovery is charged to the same budget as the observation.
const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest accepted deadline, matching the Host request budget.
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;

/// Parse `--timeout` for both `wait` and `tail`: seconds, non-zero, with at
/// most millisecond precision. The one parser keeps the two commands from
/// drifting in units or bounds.
fn parse_timeout_seconds(value: &str) -> Result<Duration, &'static str> {
    let invalid = "timeout must be positive seconds with at most three decimal places";
    let (whole, fraction) = value
        .split_once('.')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    if whole.is_empty() || !whole.bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid);
    }
    let seconds: u64 = whole.parse().map_err(|_| invalid)?;
    let milliseconds = match fraction {
        None => 0,
        Some(part)
            if !part.is_empty() && part.len() <= 3 && part.bytes().all(|c| c.is_ascii_digit()) =>
        {
            part.parse::<u64>().map_err(|_| invalid)? * 10_u64.pow(3 - part.len() as u32)
        }
        Some(_) => return Err(invalid),
    };
    let total = seconds
        .checked_mul(1000)
        .and_then(|v| v.checked_add(milliseconds))
        .ok_or(invalid)?;
    if total == 0 || total > MAX_TIMEOUT_MS {
        return Err(invalid);
    }
    Ok(Duration::from_millis(total))
}

/// Parse the download deadline and derive bounded local limits.
///
/// `--timeout` is the overall transfer budget. The idle budget follows it down
/// so a short deadline never yields an invalid limit relation.
fn download_limits(value: Option<&str>) -> Result<AttachmentLimits, CoreError> {
    let mut limits = AttachmentLimits::default();
    if let Some(value) = value {
        let timeout = parse_timeout_seconds(value)
            .map_err(|message| CoreError::InvalidInput(format!("--timeout {message}")))?;
        limits.overall_timeout = timeout;
        if limits.idle_timeout > timeout {
            limits.idle_timeout = timeout;
        }
    }
    Ok(limits)
}

/// Build one download request from the exact history save action.
///
/// The positional reference is opaque and never carries authorization scope, so
/// the owning Host-qualified session travels alongside it. An empty reference is
/// rejected before any Core or network work.
fn download_request(
    target: &SessionKey,
    reference: &str,
    destination: std::path::PathBuf,
    force: bool,
    name: Option<&str>,
) -> Result<DownloadRequest, CoreError> {
    if reference.trim().is_empty() {
        return Err(CoreError::InvalidInput(
            "attachment reference is empty; use the save action shown by `session history`".into(),
        ));
    }
    let mut request = DownloadRequest::new(
        AttachmentReference::new(target.clone(), reference),
        destination,
    )
    .overwrite(force);
    if let Some(name) = name {
        request = request.file_name(name);
    }
    Ok(request)
}

async fn queue_change(
    core: &Core,
    command: &Command,
    key: &SessionKey,
    item: &str,
    action: PendingQueueAction,
    text: &str,
) -> Result<CliOutcome, CoreError> {
    let handle = core.update_pending_queue(key, item, action, text).await?;
    let refresh = core.pending_queue(key).await;
    let refresh_status = match refresh {
        Ok(queue) if queue.available => "current",
        _ => "unavailable",
    };
    let data = json!({"command":command_data(&handle), "refresh":refresh_status});
    let human = format!(
        "{}Queue refresh: {}\n",
        render_command(&handle),
        refresh_status
    );
    Ok(CliOutcome::success(command, data, human))
}

/// The total elapsed-time budget for commands that observe a session over
/// time. It is parsed before key resolution so Host discovery is charged to the
/// same deadline as the observation itself.
fn command_budget(command: &Command) -> Result<Option<Duration>, &'static str> {
    match command {
        Command::Send { timeout, .. } => Ok(Some(match timeout.as_deref() {
            Some(value) => parse_timeout_seconds(value)?,
            None => Duration::from_secs(120),
        })),
        Command::Wait { timeout, .. } => Ok(Some(match timeout.as_deref() {
            Some(value) => parse_timeout_seconds(value)?,
            None => DEFAULT_WAIT_TIMEOUT,
        })),
        Command::Tail { once, timeout, .. } => match timeout.as_deref() {
            Some(value) => Ok(Some(parse_timeout_seconds(value)?)),
            None if *once => Ok(Some(DEFAULT_TAIL_TIMEOUT)),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

fn log_target_resolution<T>(
    diagnostics: &CliDiagnosticSink,
    core: &Core,
    target: &'static str,
    result: &Result<T, CoreError>,
) {
    diagnostics.cli_event(core.diagnostic_id(), || {
        json!({
            "event": "target_resolved",
            "target": target,
            "outcome": if result.is_ok() { "succeeded" } else { "failed" },
            "code": result.as_ref().err().map(CoreError::code),
        })
    });
}

/// Borrow the key resolved by `run_with_signal`. Every session command reaches
/// dispatch only after resolution, so a missing key is an internal invariant
/// violation rather than a user-input problem.
fn resolved_key(key: Option<&SessionKey>) -> Result<&SessionKey, CoreError> {
    key.ok_or_else(|| CoreError::Internal("session key was not resolved before dispatch".into()))
}

/// What is left of a command's total deadline. `None` keeps an unbounded
/// command unbounded; an expired deadline is a timeout.
fn remaining_budget(deadline: Option<tokio::time::Instant>) -> Result<Option<Duration>, CoreError> {
    match deadline {
        Some(deadline) => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                Err(CoreError::Timeout)
            } else {
                Ok(Some(remaining))
            }
        }
        None => Ok(None),
    }
}

struct Execution {
    host: Option<String>,
    json: bool,
    yes: bool,
    show_reasoning: bool,
}

pub async fn run(
    cli: Cli,
    diagnostics: &CliDiagnosticSink,
    context: DiagnosticContext,
) -> CliOutcome {
    let secrets: Arc<dyn SecretStore> =
        Arc::new(whalerein_core::api::KeyringSecretStore::new("whalerein"));
    #[cfg(unix)]
    let secrets: Arc<dyn SecretStore> = match &cli.secrets_dir {
        Some(path) => Arc::new(whalerein_core::api::FileSecretStore::new(path)),
        None => secrets,
    };
    run_with_signal(
        cli,
        secrets,
        crate::signal::registered_interrupt(),
        diagnostics,
        context,
        &mut std::io::stdout(),
    )
    .await
}

#[cfg(test)]
async fn run_test_cli(
    parsed: Cli,
    secrets: Arc<dyn SecretStore>,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> CliOutcome {
    // Exercise dispatch on the application's stack while the test runtime
    // keeps driving its fake Access and broker sockets.
    let runtime = tokio::runtime::Handle::current();
    let (send, receive) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .stack_size(crate::CLI_STACK_BYTES)
        .spawn(move || {
            let result = runtime.block_on(async {
                let diagnostics = CliDiagnosticSink::disabled();
                run_with_signal(
                    parsed,
                    secrets,
                    signal,
                    &diagnostics,
                    DiagnosticContext::new(diagnostics.clone()),
                    &mut std::io::sink(),
                )
                .await
            });
            let _ = send.send(result);
        })
        .expect("start the CLI fixture thread");
    let result = receive.await;
    thread.join().expect("CLI fixture thread completed");
    result.expect("CLI fixture thread returned an outcome")
}

pub(crate) async fn run_with_signal<S>(
    mut parsed: Cli,
    secrets: Arc<dyn SecretStore>,
    signal: S,
    diagnostics: &CliDiagnosticSink,
    context: DiagnosticContext,
    output: &mut (impl std::io::Write + Send),
) -> CliOutcome
where
    S: std::future::Future<Output = ()>,
{
    let config = parsed.config.take();
    let profile = parsed.profile.take();
    // CLI facts use the same process outlet and sequence stream as Core, with
    // the CLI producer role. A disabled context stays a no-op.
    #[cfg(any(test, feature = "bench"))]
    let cli_bench = context.bench_for(Producer::Cli);
    let json = parsed.json;
    let yes = parsed.yes;
    let show_reasoning = parsed.show_reasoning;
    crate::output::set_full_tool_output(parsed.full);
    let (mut command, host) = parsed.into_command();
    diagnostics.cli_event(context.trace_id(), || {
        json!({
            "event": "command_started",
            "command": command.name(),
            "configuration_source": if config.is_some() { "explicit" } else { "default" },
        })
    });
    if let Command::Send { operation_id, .. } = &mut command {
        operation_id.get_or_insert_with(Core::new_command_id);
    }
    let cli = Execution {
        host,
        json,
        yes,
        show_reasoning,
    };
    #[cfg(any(test, feature = "bench"))]
    let (request_kind, request_token) = cli_request_identity(&cli_bench, &command);
    #[cfg(any(test, feature = "bench"))]
    cli_bench.emit(BenchEvent::CliRequest {
        request: request_token.clone(),
        attempt: 1,
        kind: request_kind,
        stage: CliRequestStage::Invoke,
        outcome: None,
        code: None,
    });
    let config = match crate::profile::Configuration::resolve(config, profile, &command) {
        Ok(config) => config,
        Err(error) => {
            diagnostics.cli_event(
                context.trace_id(),
                || json!({"event": "configuration_failed", "code": error.code()}),
            );
            return core_error_outcome(&command, error);
        }
    };
    if config.managed
        && matches!(
            crate::profile::configuration_exists(&config.path),
            Ok(false)
        )
    {
        if matches!(command, Command::UseProfile { .. }) {
            return CliOutcome::local_failure(
                &command, "not_found",
                "Profile does not exist. Create it with `whalerein login --profile NAME --environment ENV`.", 3,
            );
        }
        let hint = "Run `whalerein login` to set up production, or `whalerein login --environment local` for local Cloud. Include --profile NAME to set up a named profile.";
        if matches!(command, Command::AccountStatus) {
            return CliOutcome::success(
                &command,
                json!({"account_state": "signed_out", "device_access": "sign_in_required"}),
                format!("Account: signed out\n{hint}"),
            );
        }
        return CliOutcome::local_failure(&command, "authentication_required", hint, 4);
    }
    let core = match Core::open_with_diagnostics(&config.path, secrets, context) {
        Ok(core) => core,
        Err(error) => return core_error_outcome(&command, error),
    };
    if let Err(error) = config.validate_environment(&core, &command) {
        return core_error_outcome(&command, error);
    }
    if let Command::UseProfile { name } = &command {
        return match config.activate() {
            Ok(()) => CliOutcome::success(
                &command,
                json!({"profile": name}),
                format!("Using profile {name}."),
            ),
            Err(error) => core_error_outcome(&command, error),
        };
    }
    if let Command::Sessions { host, .. }
    | Command::Models { host, .. }
    | Command::SessionCreate { host, .. } = &mut command
    {
        let resolved = core.resolve_operation_host(cli.host.as_deref()).await;
        log_target_resolution(diagnostics, &core, "host", &resolved);
        *host = match resolved {
            Ok(host) => host,
            Err(error) => return core_error_outcome(&command, error),
        };
    }
    // The total `wait`/`tail` deadline starts before session resolution, so a
    // slow authorized-Host discovery cannot extend the observation window.
    let started = tokio::time::Instant::now();
    let budget = match command_budget(&command) {
        Ok(budget) => budget,
        Err(error) => {
            return CliOutcome::local_failure(&command, "invalid_argument", error, 2);
        }
    };
    let deadline = budget.map(|budget| started + budget);

    // Resolve the Host-qualified key exactly once, before dispatch. The key
    // travels with the request; no ambient Host scope is installed.
    let key = if let Some(session) = command.session_id() {
        let resolve = async {
            core.operation_session_key(cli.host.as_deref(), session)
                .await
        };
        let resolved = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, resolve).await {
                Ok(resolved) => resolved,
                Err(_) => Err(CoreError::Timeout),
            },
            None => resolve.await,
        };
        log_target_resolution(diagnostics, &core, "session", &resolved);
        match resolved {
            Ok(key) => Some(key),
            Err(error) => return core_error_outcome(&command, error),
        }
    } else {
        None
    };
    let key = key.as_ref();

    // `answer` owns a richer interrupt path: it asks the Host to cancel the
    // open answer and only then reports unknown. Racing that against the
    // generic handler would exit before the cancellation request is sent.
    let may_submit = may_submit(&command);
    let before = if may_submit {
        pending_commands(&core)
    } else {
        Vec::new()
    };
    let mut signal = std::pin::pin!(signal);
    let cancellation = Cancellation::new();
    let result = if matches!(command, Command::Answer { .. }) {
        dispatch(
            &core,
            &cli,
            &command,
            key,
            deadline,
            &cancellation,
            output,
            #[cfg(any(test, feature = "bench"))]
            &cli_bench,
        )
        .await
    } else if matches!(command, Command::SessionDownload { .. }) {
        // A download owns a local cancellation token so Core drops its Host
        // transfer, releases reservations and removes staging before the
        // process reports cancellation. Dropping the future would skip those
        // bounded cleanup stages.
        let mut work = Box::pin(dispatch(
            &core,
            &cli,
            &command,
            key,
            deadline,
            &cancellation,
            output,
            #[cfg(any(test, feature = "bench"))]
            &cli_bench,
        ));
        let interrupted = tokio::select! {
            result = &mut work => Some(result),
            _ = &mut signal => None,
        };
        match interrupted {
            Some(result) => result,
            None => {
                cancellation.cancel();
                match tokio::time::timeout(Duration::from_secs(5), &mut work).await {
                    Ok(result) => result,
                    Err(_) => Ok(finish_core_result(
                        &core,
                        &command,
                        Err(CoreError::Cancelled),
                    )),
                }
            }
        }
    } else {
        // The dispatch future is boxed so the interrupt branch can drop it
        // *before* the cleanup window: dropping a `wait` future runs Core's
        // observation guard, which sends CancelSessionWait from a spawned task.
        let mut work = Box::pin(dispatch(
            &core,
            &cli,
            &command,
            key,
            deadline,
            &cancellation,
            output,
            #[cfg(any(test, feature = "bench"))]
            &cli_bench,
        ));
        tokio::select! {
            result = &mut work => result,
            _ = &mut signal => {
                if let Command::Send { operation_id: Some(id), .. } = &command {
                    drop(work);
                    return if matches!(core.send_operation(id), Err(CoreError::NotFound(_))) {
                        CliOutcome::local_failure(&command, "cancelled", "Cancelled before reserving the send operation.", 2)
                    } else {
                        uncertain_send(&core, &command, id, key)
                    };
                }
                if matches!(command, Command::Connect { .. }) {
                    drop(work);
                    if let Ok(Some((id, host))) = pending_pairing(&core, &command) {
                        return uncertain_pairing(&core, &command, &id, &host);
                    }
                    return CliOutcome::local_failure(&command, "cancelled", "Host connection cancelled.", 2);
                }
                let after = if may_submit {
                    pending_commands(&core)
                } else {
                    Vec::new()
                };
                let outcome = crate::signal::interruption_outcome(
                    &command,
                    &before,
                    &after,
                    core.diagnostic_id(),
                );
                if outcome.exit == 7 {
                    let _ = core.save_failure("unknown");
                }
                drop(work);
                if matches!(command, Command::Wait { .. }) {
                    // Give the best-effort CancelSessionWait a bounded window so
                    // a Ctrl-C never leaves a Host wait claim behind.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                return outcome;
            }
        }
    };
    #[cfg(any(test, feature = "bench"))]
    cli_bench.emit(BenchEvent::CliRequest {
        request: request_token,
        attempt: 1,
        kind: request_kind,
        stage: CliRequestStage::Terminal,
        outcome: Some(cli_request_outcome(&result)),
        code: result.as_ref().err().map(|error| error.code().to_owned()),
    });
    let result = match result {
        Ok(outcome) if outcome.exit == 0 && matches!(command, Command::Login { .. }) => {
            config.activate().map(|()| outcome)
        }
        result => result,
    };
    let mut outcome = finish_core_result(&core, &command, result);
    if let Some(key) = key {
        outcome.set_session_target(&command, key);
    }
    outcome
}

/// Commands that can create a journaled command identity. Only these need the
/// pre-dispatch pending snapshot; read-only commands must not open the cache
/// just to answer an interrupt (opening it changes revocation retention
/// reporting).
fn may_submit(command: &Command) -> bool {
    matches!(
        command,
        Command::Approve { .. }
            | Command::Reject { .. }
            | Command::Interrupt { .. }
            | Command::SessionCreate { .. }
            | Command::SessionFork { .. }
            | Command::QuestionCancel { .. }
            | Command::Answer { .. }
            | Command::Recover { .. }
            | Command::Model {
                action: ModelAction::Set { .. },
            }
            | Command::Queue {
                action: QueueCommand::Edit { .. }
                    | QueueCommand::Remove { .. }
                    | QueueCommand::Steer { .. },
            }
    )
}

/// Human outcome of a successful revocation.
///
/// The unverified branch is a warning with a concrete next step: review the
/// retained identities before pairing again and never reuse the old identity.
fn revoke_human(unverified: bool) -> String {
    let mut human = "Revoked this device's grants. Local identity was kept.\n".to_owned();
    if unverified {
        human.push_str(
            "Unable to verify whether unconfirmed command or pairing identities were retained.\nReview them with `whalerein operation list` before pairing again; do not reuse the old identity.\n",
        );
    }
    human
}

/// Human sentence for the child working directory of a fork.
///
/// A fork is complete once the child identity is confirmed; the directory is a
/// best-effort second read. When that read fails the fork stays successful and
/// the sentence says so instead of silently omitting the directory.
fn fork_directory_sentence(
    working_directory: Option<&str>,
    working_directory_error: Option<&str>,
) -> String {
    match (working_directory, working_directory_error) {
        (Some(directory), _) => format!(" Directory: {}.", crate::output::sanitize_field(directory)),
        (None, Some(error)) => format!(
            " The child working directory could not be read ({}); the child still exists and must not be retried or deleted.",
            crate::output::sanitize_field(error)
        ),
        (None, None) => String::new(),
    }
}

fn pending_pairing(core: &Core, command: &Command) -> Result<Option<(String, String)>, CoreError> {
    match core.client_config().service {
        ClientService::WhaleReinCloud => {
            let Command::Connect {
                host: Some(target), ..
            } = command
            else {
                return Ok(None);
            };
            Ok(core
                .pending_cloud_pairings()?
                .into_iter()
                .find(|(_, host)| host == target))
        }
        ClientService::Standalone => core.pending_standalone_pairing(),
    }
}

fn pending_commands(core: &Core) -> Vec<whalerein_core::api::PendingCommand> {
    core.pending_commands().unwrap_or_default()
}

fn finish_core_result(
    core: &Core,
    command: &Command,
    result: Result<CliOutcome, CoreError>,
) -> CliOutcome {
    match result {
        Ok(outcome) => outcome,
        Err(error) => {
            if matches!(command, Command::Connect { .. })
                && matches!(
                    error,
                    CoreError::Unavailable(_)
                        | CoreError::Timeout
                        | CoreError::UnknownResult
                        | CoreError::PairingCommittedUnconfirmed
                        | CoreError::PairingCommittedUnavailable
                )
            {
                if let Ok(Some((id, host))) = pending_pairing(core, command) {
                    return uncertain_pairing(core, command, &id, &host);
                }
            }
            let mut outcome = core_error_outcome(command, error);
            if let Some(error) = outcome.error.as_mut() {
                error.diagnostic_id = Some(core.diagnostic_id().to_owned());
                if !matches!(command, Command::AccountStatus | Command::Hosts) {
                    let _ = core.save_failure(&error.code);
                }
            }
            outcome
        }
    }
}

async fn resolve_cloud_connect_host(
    core: &Core,
    selector: Option<&str>,
) -> Result<String, CoreError> {
    // Public Host identifiers can always go straight to the pairing and
    // recovery path, even if this directory read would fail.
    if let Some(id) =
        selector.filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(id.into());
    }
    let hosts = core.account_hosts().await?;
    if let Some(id) = selector.filter(|id| hosts.iter().any(|host| host.host_id == *id)) {
        return Ok(id.into());
    }
    let mut matches = hosts.into_iter().filter(|host| match selector {
        Some(name) => host.display_name == name,
        None => host.online && (host.pairing_eligible || host.device_access == "ready"),
    });
    let first = matches.next().ok_or_else(|| {
        CoreError::NotFound("No matching Host is available. Run `whalerein host list`.".into())
    })?;
    if matches.next().is_some() {
        return Err(CoreError::InvalidInput(
            "Several Hosts match. Run `whalerein host list`, then `whalerein host connect HOST_ID`.".into(),
        ));
    }
    Ok(first.host_id)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    core: &Core,
    cli: &Execution,
    command: &Command,
    key: Option<&SessionKey>,
    deadline: Option<tokio::time::Instant>,
    cancellation: &Cancellation,
    output: &mut (impl std::io::Write + Send),
    #[cfg(any(test, feature = "bench"))] cli_bench: &BenchContext,
) -> Result<CliOutcome, CoreError> {
    let result = match command {
        Command::AccountRevokeAllSessions | Command::AccountRevokeSession { .. } => {
            let prompt = if matches!(command, Command::AccountRevokeAllSessions) {
                "Sign out every WhaleRein Cloud app session for this account, including this CLI?"
            } else {
                "Sign out the specified WhaleRein Cloud app session?"
            };
            if let Err(outcome) = require_destructive_confirmation(command, cli, prompt) {
                return Ok(outcome);
            }
            crate::account::run(core, command).await
        }
        Command::Login { .. }
        | Command::AccountStatus
        | Command::AccountSessions
        | Command::Logout => crate::account::run(core, command).await,
        Command::DefaultHost { host } => {
            core.select_default_host(host).await?;
            Ok(CliOutcome::success(
                command,
                json!({"host_id": host}),
                format!("Default Host: {host}"),
            ))
        }
        Command::Connect {
            invite_stdin: true,
            fingerprint,
            name,
            ..
        } => {
            if core.client_config().service != ClientService::Standalone {
                return Err(CoreError::InvalidInput(
                    "Use Standalone configuration for an invitation".into(),
                ));
            }
            pair(
                core,
                command,
                cli,
                "-",
                fingerprint.as_deref(),
                name.as_deref(),
            )
            .await
        }
        Command::Connect { host, .. } => {
            if core.client_config().service == ClientService::WhaleReinCloud {
                let selected = resolve_cloud_connect_host(core, host.as_deref()).await?;
                let outcome = core.connect_cloud(&selected).await?;
                let data = json!({"host_id": selected, "connection": outcome});
                finish_host_connect(core, command, cli, &selected, data, HOST_CONNECT_TIMEOUT).await
            } else if let Some(host) = host {
                finish_host_connect(
                    core,
                    command,
                    cli,
                    host,
                    json!({"host_id": host}),
                    HOST_CONNECT_TIMEOUT,
                )
                .await
            } else {
                Err(CoreError::InvalidInput(
                    "Pass the Standalone Host ID or an invitation with --invite-stdin.".into(),
                ))
            }
        }
        Command::UseProfile { .. } => unreachable!("profile is handled before dispatch"),
        Command::Hosts if core.client_config().service == ClientService::WhaleReinCloud => {
            crate::account::run(core, command).await
        }
        Command::HostStatus { host } => {
            let Some(host_id) = host.clone().or_else(|| core.default_host().ok().flatten()) else {
                return Ok(CliOutcome::local_failure(
                    command,
                    "invalid_argument",
                    "Select a Host with --host or `whalerein host default`.",
                    2,
                ));
            };
            // The probe is the point: a reported state always means "right
            // now", never a cached value from an earlier session. A failed
            // probe keeps its honest state plus code rather than falling back
            // to directory presence.
            let observation = core.observe_host_connection(&host_id).await;
            Ok(CliOutcome::success(
                command,
                json!({
                    "host_id": host_id,
                    "connection": host_connection_data(&observation),
                }),
                render_host_status(&host_id, &observation),
            ))
        }
        Command::Hosts => match core.inspect_regional_hosts().await {
            Ok(hosts) => Ok(CliOutcome::success(
                command,
                hosts_data(&hosts),
                render_hosts(&hosts),
            )),
            Err(error) => Err(error),
        },
        Command::HostShow => {
            let host_id = core.resolve_operation_host(cli.host.as_deref()).await?;
            let (catalog, snapshot) =
                tokio::try_join!(core.list_sources(&host_id), core.runtime_snapshot(&host_id))?;
            let human = format!(
                "Host {} · {} connected clients\n{}",
                sanitize_field(&host_id),
                snapshot.connected_clients,
                render_agents(&host_id, &catalog.instances),
            );
            Ok(CliOutcome::success(
                command,
                json!({
                    "host_id": host_id,
                    "connected_clients": snapshot.connected_clients,
                    "agents": catalog.instances,
                }),
                human,
            ))
        }
        Command::AgentList => {
            let host_id = core.resolve_agent_host(cli.host.as_deref()).await?;
            let catalog = core.list_sources(&host_id).await?;
            let human = render_agents(&host_id, &catalog.instances);
            Ok(CliOutcome::success(
                command,
                json!({"host_id": host_id, "agents": catalog.instances}),
                human,
            ))
        }
        Command::AgentShow { agent } => {
            let host_id = core.resolve_agent_host(cli.host.as_deref()).await?;
            let catalog = core.list_sources(&host_id).await?;
            let selected = catalog.resolve_agent(agent)?;
            Ok(CliOutcome::success(
                command,
                json!({"host_id": host_id, "agent": selected}),
                render_agent(&host_id, selected),
            ))
        }
        Command::Sessions {
            host,
            instance,
            all,
            search,
            limit,
        } => {
            let mut list = core.sessions_for(host, instance.as_deref()).await?;
            retain_visible_sessions(&mut list, *all);
            if let Some(search) = search {
                let search = search.to_lowercase();
                list.sessions
                    .retain(|session| session.title.to_lowercase().contains(&search));
            }
            let total = list.sessions.len();
            if let Some(limit) = limit.or_else(|| (!*all && !cli.json).then_some(20)) {
                list.sessions.truncate(limit as usize);
            }
            let mut data = sessions_data(host, &list);
            data["total"] = json!(total);
            let catalog = if cli.json || list.sessions.is_empty() || list.source == "cache" {
                None
            } else if let Some(catalog) = core.cached_sources(host) {
                Some(catalog)
            } else {
                core.list_sources(host).await.ok()
            };
            Ok(CliOutcome::success(
                command,
                data,
                render_sessions(&list, total, catalog.as_ref()),
            ))
        }
        Command::Models { host, instance } => {
            match core.list_models_in(host, instance.as_deref()).await {
                Ok(catalog) => Ok(CliOutcome::success(
                    command,
                    json!(catalog),
                    render_models(&catalog),
                )),
                Err(error) => Err(error),
            }
        }
        Command::Model {
            action: ModelAction::Get { .. },
        } => {
            let key = resolved_key(key)?;
            match core.read_session_model(key).await {
                Ok(selection) => Ok(CliOutcome::success(
                    command,
                    json!(selection),
                    render_session_model(&selection),
                )),
                Err(error) => Err(error),
            }
        }
        Command::Model {
            action:
                ModelAction::Set {
                    session,
                    provider,
                    model,
                    effort,
                    instance,
                    ..
                },
        } => {
            let key = resolved_key(key)?;
            // Re-selecting the effective next model is a no-op. It must not
            // journal a second indistinguishable pending command (QMQ-10).
            if let Ok(current) = core.read_session_model(key).await {
                if model_selection_matches(&current, provider, model, effort.as_deref()) {
                    return Ok(CliOutcome::success(
                        command,
                        json!({"session": session, "selection": current.next, "noop": true}),
                        "Already selected; no command was sent.\n",
                    ));
                }
            }
            match core
                .select_session_model_in(
                    key,
                    provider,
                    model,
                    effort.as_deref(),
                    instance.as_deref(),
                )
                .await
            {
                Ok(handle) => Ok(CliOutcome::success(
                    command,
                    command_data(&handle),
                    render_command(&handle),
                )),
                Err(error) => Err(error),
            }
        }
        Command::SessionFork { session } => match core
            .fork_session_outcome(resolved_key(key)?)
            .await
        {
            Ok(outcome) => {
                let handle = outcome.handle;
                let created = handle.lifecycle_receipt.as_ref().is_some_and(|receipt| {
                    !receipt.session_id.is_empty()
                        && matches!(receipt.disposition.as_str(), "READY" | "READY_WITH_WARNING")
                });
                let human = match &handle.lifecycle_receipt {
                        Some(receipt) if created => format!(
                            "Session {} forked from {}. The child shares the working directory; no worktree is created.{}{}\n",
                            crate::output::sanitize_field(&receipt.session_id),
                            crate::output::sanitize_field(session),
                            fork_directory_sentence(
                                outcome.working_directory.as_deref(),
                                outcome.working_directory_error.as_deref(),
                            ),
                            if receipt.warning_code.is_some() {
                                " Workspace attachment is incomplete; the child exists and must not be retried or deleted."
                            } else {
                                ""
                            }
                        ),
                        _ => render_lifecycle_outcome(&handle)
                            .unwrap_or_else(|| render_command(&handle)),
                    };
                let mut data = command_data(&handle);
                if let Some(cwd) = &outcome.working_directory {
                    data["working_directory"] = json!(cwd);
                }
                if let Some(error) = &outcome.working_directory_error {
                    data["working_directory_error"] = json!(error);
                }
                let mut outcome = CliOutcome::lifecycle(
                    command,
                    &handle,
                    lifecycle_error_code(&handle),
                    human,
                    lifecycle_exit_code(&handle),
                );
                // `lifecycle()` rebuilds the data payload from the handle, so
                // the fork-only directory fields are installed afterwards.
                outcome.data = Some(data);
                Ok(outcome)
            }
            Err(error) => Err(error),
        },
        Command::SessionCreate {
            host,
            cwd,
            workspace,
            preset,
            session_id,
            instance,
        } => {
            match core
                .create_session_in(
                    host,
                    CreateSessionInput {
                        cwd: cwd.clone(),
                        workspace_id: workspace.clone(),
                        agent_preset: preset.clone(),
                        preferred_session_id: session_id.clone(),
                    },
                    instance.as_deref(),
                )
                .await
            {
                Ok(handle) => {
                    let human = match &handle.lifecycle_receipt {
                        Some(receipt) if receipt.disposition == "READY_WITH_WARNING" => format!(
                            "Session {} is ready with a warning: {}.\nThe session was created; do not retry or delete it.\n",
                            receipt.session_id,
                            receipt.warning_code.as_deref().unwrap_or("workspace attach incomplete")
                        ),
                        Some(receipt) if receipt.disposition == "READY" => {
                            format!("Session {} is ready.\n", receipt.session_id)
                        }
                        _ => render_lifecycle_outcome(&handle)
                            .unwrap_or_else(|| render_command(&handle)),
                    };
                    Ok(CliOutcome::lifecycle(
                        command,
                        &handle,
                        lifecycle_error_code(&handle),
                        human,
                        lifecycle_exit_code(&handle),
                    ))
                }
                Err(error) => Err(error),
            }
        }
        Command::CommandsPending => {
            let sends = core.send_operations()?;
            let commands = if core.is_paired() {
                core.pending_commands()?
            } else {
                Vec::new()
            };
            let pairings = match core.client_config().service {
                ClientService::WhaleReinCloud => core.pending_cloud_pairings()?,
                ClientService::Standalone => {
                    core.pending_standalone_pairing()?.into_iter().collect()
                }
            };
            let mut human = String::new();
            for send in &sends {
                human.push_str(&format!(
                    "{}  {}  {}\n",
                    send.operation_id, send.target.host_id, send.target.session_id
                ));
            }
            for entry in &commands {
                if sends
                    .iter()
                    .all(|send| send.operation_id != entry.request_id)
                {
                    human.push_str(&format!(
                        "{}  {}  {}\n",
                        entry.request_id,
                        entry.host_id,
                        entry.status.as_str()
                    ));
                }
            }
            for (id, host) in &pairings {
                human.push_str(&format!("{id}  {host}  pairing\n"));
            }
            let pairing_history = if core.data_dir().is_dir() {
                core.pairing_history()?
            } else {
                Vec::new()
            };
            if !pairing_history.is_empty() {
                human.push_str(&render_pairing_history(&pairing_history));
            }
            if human.is_empty() {
                human.push_str("No retained operations.\n");
            }
            Ok(CliOutcome::success(
                command,
                json!({"sends": sends, "pending_commands": commands, "pending_pairing": pairings.first(), "pending_pairings": pairings, "pairing_history": pairing_history}),
                human,
            ))
        }
        Command::Recover { request } => {
            if core.has_cloud_pairing_operation(request)? {
                let outcome = core.recover_cloud_pairing(request).await?;
                let human = render_pair(&outcome);
                return Ok(CliOutcome::success(
                    command,
                    json!({"operation_id": request, "connection": outcome}),
                    human,
                ));
            }
            if core.has_standalone_pairing_operation(request)? {
                let outcome = core.recover_standalone_pairing(request).await?;
                let human = render_pair(&outcome);
                return Ok(CliOutcome::success(
                    command,
                    json!({"operation_id": request, "connection": outcome}),
                    human,
                ));
            }
            match core.recover_send_operation(request).await {
                Ok(operation) => {
                    render_send(
                        core,
                        command,
                        operation,
                        false,
                        Some(Duration::from_secs(120)),
                        cli.show_reasoning,
                    )
                    .await
                }
                Err(CoreError::NotFound(_)) => {
                    let handle = core.recover_pending_command(request).await?;
                    Ok(CliOutcome::success(
                        command,
                        command_data(&handle),
                        render_command(&handle),
                    ))
                }
                Err(CoreError::UnknownResult | CoreError::Timeout | CoreError::Unavailable(_)) => {
                    Ok(uncertain_send(core, command, request, None))
                }
                Err(error) => Err(error),
            }
        }
        Command::Tail { once, .. } => {
            let key = resolved_key(key)?;
            // Resolution already ran inside the same budget, so tail gets only
            // what is left of the original deadline.
            let timeout = remaining_budget(deadline)?;
            tail(
                core,
                command,
                cli,
                key,
                *once,
                timeout,
                output,
                #[cfg(any(test, feature = "bench"))]
                cli_bench,
            )
            .await
        }
        Command::Wait {
            fail_on_timeout, ..
        } => {
            let key = resolved_key(key)?;
            let timeout_ms = remaining_budget(deadline)?
                .map(|remaining| remaining.as_millis() as u64)
                .unwrap_or(DEFAULT_WAIT_TIMEOUT.as_millis() as u64);
            if timeout_ms == 0 {
                return Err(CoreError::Timeout);
            }
            match core.wait_session(key, timeout_ms).await {
                Ok(observation) => {
                    let mut outcome = CliOutcome::success(
                        command,
                        serde_json::to_value(&observation).unwrap_or_else(|_| json!({})),
                        format!(
                            "Session {}: {:?}\n",
                            crate::output::sanitize_field(&observation.session_id),
                            observation.reason
                        ),
                    );
                    if *fail_on_timeout && observation.reason == WaitReason::Timeout {
                        // A timeout observation that is configured to fail is
                        // an error envelope with data, matching `tail` instead
                        // of a bare non-zero exit with `error: null`.
                        outcome.exit = 7;
                        outcome.error = Some(crate::output::CliError::new(
                            "timeout",
                            "wait deadline expired before the session settled",
                        ));
                    }
                    Ok(outcome)
                }
                Err(error) => Err(error),
            }
        }
        Command::Sync { .. } => {
            let target = resolved_key(key)?;
            let (summary, cached) = core.session_details(target).await?;
            let source = if cached { "cache" } else { "remote" };
            let catalog = if cached || cli.json {
                None
            } else {
                core.list_sources(&target.host_id).await.ok()
            };
            Ok(CliOutcome::success(
                command,
                json!({ "target": target, "session": summary, "source": source }),
                crate::output::render_session_details(&summary, cached, catalog.as_ref()),
            ))
        }
        Command::History {
            cache,
            continuation,
            message,
            max_messages,
            max_bytes,
            ..
        } => {
            let target = resolved_key(key)?;
            if let Some(reference) = message {
                let reference: MessageReference = reference.parse()?;
                if reference.session() != target {
                    return Err(CoreError::InvalidInput(
                        "message reference belongs to another session; use the session that owns it".into(),
                    ));
                }
                let message = core.history_message(&reference).await?;
                Ok(CliOutcome::success(
                    command,
                    history_message_data(target, &reference, &message, cli.show_reasoning),
                    render_history_message(target, &reference, &message, cli.show_reasoning),
                ))
            } else {
                let mut request = HistoryPageRequest::new(target.clone());
                if *cache {
                    request = request.cache();
                }
                if let Some(value) = continuation {
                    request.continuation = Some(value.parse()?);
                }
                if let Some(value) = max_messages {
                    if *value == 0 {
                        return Err(CoreError::InvalidInput(
                            "--max-messages must be at least 1".into(),
                        ));
                    }
                    request.max_messages = *value;
                }
                if let Some(value) = max_bytes {
                    if *value == 0 {
                        return Err(CoreError::InvalidInput(
                            "--max-bytes must be at least 1".into(),
                        ));
                    }
                    request.max_bytes = *value;
                }
                let page = core.history_page(&request).await?;
                Ok(CliOutcome::success(
                    command,
                    history_page_data(target, &page, cli.show_reasoning),
                    render_history_page(target, &page, cli.show_reasoning),
                ))
            }
        }
        Command::SessionDownload {
            reference,
            to,
            force,
            name,
            timeout,
            session: _,
        } => {
            let target = key.ok_or_else(|| {
                CoreError::InvalidInput(
                    "session download requires the session ID shown by the history save action"
                        .into(),
                )
            })?;
            let limits = download_limits(timeout.as_deref())?;
            let request = download_request(target, reference, to.clone(), *force, name.as_deref())?;
            let mut progress = DownloadProgressRenderer::new(cli.json);
            let result = core
                .download_attachment_with_limits(request, limits, cancellation, |update| {
                    if let Some(line) = progress.report(update) {
                        let _ = crate::stream::to_stderr(line.as_bytes());
                    }
                })
                .await?;
            Ok(CliOutcome::success(
                command,
                download_data(target, reference, &result),
                render_download(&result),
            ))
        }
        Command::Send {
            text,
            stdin,
            file,
            image,
            delivery,
            detach,
            operation_id,
            ..
        } => {
            let target = resolved_key(key)?;
            let id = operation_id
                .as_deref()
                .ok_or_else(|| CoreError::Internal("operation ID not prepared".into()))?;
            let images = whalerein_core::api::load_message_images(image)?;
            let input = read_message_input(text, *stdin, file.as_deref())?;
            if input.trim().is_empty() && images.is_empty() {
                return Err(CoreError::InvalidInput(
                    "Provide a message or an image.".into(),
                ));
            }
            let work = core.submit_message_operation_with_images(
                id,
                target,
                &input,
                (*delivery).into(),
                &images,
            );
            let result = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, work)
                    .await
                    .unwrap_or(Err(CoreError::Timeout)),
                None => work.await,
            };
            match result {
                Ok(operation) => {
                    render_send(
                        core,
                        command,
                        operation,
                        *detach,
                        remaining_budget(deadline).ok().flatten(),
                        cli.show_reasoning,
                    )
                    .await
                }
                Err(CoreError::UnknownResult | CoreError::Timeout | CoreError::Unavailable(_)) => {
                    Ok(uncertain_send(core, command, id, Some(target)))
                }
                Err(error) => Err(error),
            }
        }
        Command::Approvals { session, request } => {
            if let Some(approval_id) = request {
                // APPR-03 read path: one approval's live or terminal state.
                // A known id is success; an unknown id stays not_found (exit 3).
                let host = core.resolve_operation_host(cli.host.as_deref()).await?;
                return match core.get_approval(&host, approval_id).await {
                    Ok(approval) => Ok(CliOutcome::success(
                        command,
                        approval_data(&approval),
                        render_approval(&approval),
                    )),
                    Err(error) => Err(error),
                };
            }
            // With a session the resolved key names the Host. Without a
            // session, only an explicit --host can scope the empty-session
            // listing; the session-less, Host-less shape stays the same input
            // error it always was instead of listing every Host's approvals.
            let (host, session_id) = match session.as_deref() {
                Some(session) => {
                    let key = resolved_key(key)?;
                    (key.host_id.clone(), session.to_owned())
                }
                None => match cli.host.as_deref() {
                    Some(_) => (
                        core.resolve_operation_host(cli.host.as_deref()).await?,
                        String::new(),
                    ),
                    None => return Err(CoreError::InvalidInput("session identity missing".into())),
                },
            };
            match core.list_approvals(&host, &session_id).await {
                Ok(approvals) => Ok(CliOutcome::success(
                    command,
                    json!({ "session_id": session_id, "approvals": approvals }),
                    render_approvals(&approvals, &host),
                )),
                Err(error) => Err(error),
            }
        }
        Command::Questions { cursor, .. } => {
            let key = resolved_key(key)?;
            // One-shot list on the shared Core question reader; observation and
            // listing never acquire a native question claim.
            match core.read_questions(key, cursor).await {
                Ok(page) => Ok(CliOutcome::success(
                    command,
                    json!(page),
                    render_questions(&page, &key.host_id),
                )),
                Err(error) => Err(error),
            }
        }
        Command::Answer {
            batch,
            epoch,
            version,
            digest,
            phase,
            input,
            command_id,
            ..
        } => {
            let expected = match (epoch.as_ref(), version, digest.as_deref(), phase.as_deref()) {
                (Some(epoch), Some(version), Some(digest), Some(phase)) => {
                    validate_requested_question_phase(phase)?;
                    let digest = parse_digest(digest)
                        .map_err(|error| CoreError::InvalidInput(error.message))?;
                    Some((epoch, *version, digest, phase))
                }
                _ => None,
            };
            let key = resolved_key(key)?;
            if input.is_none() && (cli.json || !std::io::stdin().is_terminal()) {
                return Err(CoreError::InvalidInput(
                    "Run in a terminal to answer interactively, or supply --input FILE.".into(),
                ));
            }
            match core.read_question(key, batch).await {
                Ok(current) => {
                    validate_source_question_phase(&current.phase)?;
                    if expected
                        .as_ref()
                        .is_some_and(|(epoch, version, digest, phase)| {
                            &current.source_epoch != *epoch
                                || current.version != *version
                                || &current.digest != digest
                                || current.phase != *phase
                        })
                    {
                        return Err(CoreError::Conflict(
                            "question changed; refresh before answering".into(),
                        ));
                    }
                    if !current.answerable || current.content_unavailable {
                        return Err(CoreError::Conflict("Question content is unavailable or cannot be answered. Refresh the question list.".into()));
                    }
                    let answers = if let Some(path) = input {
                        let answers = read_question_answers(path)
                            .map_err(|error| CoreError::InvalidInput(error.message))?;
                        if expected.is_none() {
                            if !cli.yes {
                                for question in &current.questions {
                                    eprint!("{}", crate::output::render_question_item(question));
                                }
                            }
                            if let Err(outcome) = require_destructive_confirmation(
                                command,
                                cli,
                                "Submit answers to this question batch?",
                            ) {
                                return Ok(outcome);
                            }
                        }
                        answers
                    } else {
                        let answers = prompt_question_answers(&current)?;
                        if let Err(outcome) =
                            require_destructive_confirmation(command, cli, "Submit these answers?")
                        {
                            return Ok(outcome);
                        }
                        answers
                    };
                    let actual_id = command_id.clone().unwrap_or_else(Core::new_command_id);
                    let answer =
                        core.answer_question_with_id(key, &current, answers, Some(&actual_id));
                    let (outcome, interrupted) = if current.phase == "QUESTION_OPEN" {
                        match wait_open_answer(answer, crate::signal::interrupt(), || core.cancel_question_answer(key, &actual_id),
                            Duration::from_millis(whalerein_core::api::CONTROL_REQUEST_TTL_MS), Duration::from_millis(250)).await {
                            OpenAnswerWait::Finished(result, interrupted) => (*result, interrupted),
                            OpenAnswerWait::CancellationRequested => {
                                return Ok(unknown_outcome(core, command, format!("Cancellation requested for command {actual_id}; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`.")))
                            }
                            OpenAnswerWait::CancellationUnconfirmed => {
                                return Ok(unknown_outcome(core, command, format!("Cancellation was not confirmed for command {actual_id}; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`.")))
                            }
                        }
                    } else {
                        (answer.await, false)
                    };
                    match outcome {
                        Ok(handle) => Ok(CliOutcome::success(
                            command,
                            command_data(&handle),
                            render_command(&handle),
                        )),
                        Err(error)
                            if interrupted
                                && matches!(
                                    error.code(),
                                    "unknown" | "channel_mismatch" | "unavailable" | "timeout"
                                ) =>
                        {
                            return Ok(unknown_outcome(core, command, format!("Outcome of command {actual_id} is unconfirmed; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`.")));
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) if error.code() == "not_found" => Err(CoreError::Conflict(
                    "question unavailable; refresh before answering".into(),
                )),
                Err(error) => Err(error),
            }
        }
        Command::QuestionCancel {
            command: command_id,
            ..
        } => match core
            .cancel_question_answer(resolved_key(key)?, command_id)
            .await
        {
            Ok(requested) => Ok(CliOutcome::success(
                command,
                json!({"cancellation_requested": requested}),
                if requested {
                    "Cancellation requested; recover the command result to confirm its outcome.\n"
                        .to_owned()
                } else {
                    question_cancel_guidance(core, command_id)
                },
            )),
            Err(error) => Err(error),
        },
        Command::Approve {
            request,
            digest,
            version,
        }
        | Command::Reject {
            request,
            digest,
            version,
        } => {
            let approve = matches!(command, Command::Approve { .. });
            let explicit_guard = match (digest, version) {
                (Some(digest), Some(version)) => Some((
                    parse_digest(digest).map_err(|error| CoreError::InvalidInput(error.message))?,
                    *version,
                )),
                _ => None,
            };
            if explicit_guard.is_none() && (cli.json || !std::io::stdin().is_terminal()) {
                return Err(CoreError::InvalidInput(
                    "Review and decide in a terminal, or supply the reviewed --digest and --version.".into(),
                ));
            }
            let host = core.resolve_operation_host(cli.host.as_deref()).await?;
            let (digest, version) = if let Some(guard) = explicit_guard {
                guard
            } else {
                let approval = core.get_approval(&host, request).await?;
                if !cli.yes {
                    eprint!("{}", render_approval(&approval));
                }
                let prompt = if approve {
                    "Approve this tool request?"
                } else {
                    "Reject this tool request?"
                };
                if let Err(outcome) = require_destructive_confirmation(command, cli, prompt) {
                    return Ok(outcome);
                }
                (approval.digest, approval.version)
            };
            let handle = if approve {
                core.approve(&host, request, &digest, version).await?
            } else {
                core.reject(&host, request, &digest, version).await?
            };
            Ok(CliOutcome::success(
                command,
                command_data(&handle),
                render_command(&handle),
            ))
        }
        Command::Queue { action } => match action {
            QueueCommand::List { .. } => {
                let key = resolved_key(key)?;
                match core.pending_queue(key).await {
                    Ok(queue) => {
                        let human = render_queue(&queue);
                        let data = serde_json::to_value(&queue).unwrap_or_else(|_| json!({}));
                        Ok(CliOutcome::success(command, data, human))
                    }
                    Err(error) => Err(error),
                }
            }
            QueueCommand::Edit {
                item,
                text,
                stdin,
                file,
                ..
            } => {
                let text = read_message_input(
                    text.as_deref().unwrap_or_default(),
                    *stdin,
                    file.as_deref(),
                )?;
                queue_change(
                    core,
                    command,
                    resolved_key(key)?,
                    item,
                    PendingQueueAction::Edit,
                    &text,
                )
                .await
            }
            QueueCommand::Remove { item, .. } => {
                queue_change(
                    core,
                    command,
                    resolved_key(key)?,
                    item,
                    PendingQueueAction::Remove,
                    "",
                )
                .await
            }
            QueueCommand::Steer { item, .. } => {
                queue_change(
                    core,
                    command,
                    resolved_key(key)?,
                    item,
                    PendingQueueAction::Promote,
                    "",
                )
                .await
            }
        },
        Command::Interrupt { .. } => match core.interrupt(resolved_key(key)?).await {
            Ok(handle) => Ok(CliOutcome::success(
                command,
                command_data(&handle),
                render_command(&handle),
            )),
            Err(error) => Err(error),
        },
        Command::Revoke if core.client_config().service == ClientService::WhaleReinCloud => {
            if let Err(outcome) = require_destructive_confirmation(
                command,
                cli,
                "Revoke this Device's Cloud Host grant?",
            ) {
                return Ok(outcome);
            }
            let host = core.resolve_operation_host(cli.host.as_deref()).await?;
            let result = core.revoke_cloud(&host).await?;
            let text = format!("Device revocation for Host {host}.");
            Ok(CliOutcome::success(
                command,
                json!({"host_id": host, "revocation": result}),
                text,
            ))
        }
        Command::Revoke => {
            // The Host selector is a Cloud-scoped promise. On a Standalone
            // profile this command revokes this device's own pairing, so a
            // named Host cannot be honored and must never be silently ignored.
            if cli.host.is_some() {
                return Ok(CliOutcome::local_failure(
                    command,
                    "invalid_argument",
                    "--host selects a WhaleRein Cloud Host and is not available for this profile; omit it to revoke this device",
                    2,
                ));
            }
            match require_destructive_confirmation(
                command,
                cli,
                "Revoke this device's grants and clear local authorization material?",
            ) {
                Err(outcome) => Ok(outcome),
                Ok(()) => match core.revoke().await {
                    Ok(outcome) => {
                        let unverified = matches!(
                            outcome.retention,
                            whalerein_core::api::RevocationRetention::Unverified
                        );
                        let human = revoke_human(unverified);
                        Ok(CliOutcome::success(
                            command,
                            json!({ "device_id":outcome.device_id, "revoked":true, "revoked_retention_unverified":unverified }),
                            human,
                        ))
                    }
                    Err(error) => Err(error),
                },
            }
        }
        Command::RotateDevice => {
            if let Err(outcome) = require_destructive_confirmation(
                command,
                cli,
                "Rotate this client key? Every Host grant will be revoked and every Host must be re-paired.",
            ) {
                return Ok(outcome);
            }
            core.rotate_device().await?;
            Ok(CliOutcome::success(
                command,
                json!({ "client_key_rotated": true, "re_pair_required": true }),
                "Client key rotated. Revoke is complete; re-pair every Host.",
            ))
        }
        Command::Forget { local_only } => {
            if let Err(outcome) =
                require_destructive_confirmation(command, cli, "Forget this local device identity?")
            {
                return Ok(outcome);
            }
            if !local_only && core.is_paired() {
                let _ = core.hosts().await;
            }
            let forgotten = if *local_only {
                core.forget_local_device()
            } else {
                core.forget_device()
            };
            forgotten.map(|()| {
                CliOutcome::success(
                    command,
                    json!({
                        "identity_forgotten": true,
                        "local_only": local_only,
                        "remote_grant_may_remain": local_only,
                    }),
                    if *local_only {
                        "Forgot local identity. The remote grant may still be active; revoke the old device in host settings before reusing that identity.\n"
                    } else {
                        "Forgot this local device identity.\n"
                    },
                )
            })
        }
        Command::Doctor {
            export,
            clear_diagnostics,
        } => {
            if *clear_diagnostics {
                core.clear_diagnostics().map(|()| {
                    CliOutcome::success(
                        command,
                        json!({"diagnostics_cleared": true}),
                        "Cleared local diagnostic history.\n",
                    )
                })
            } else {
                doctor(core, command, cli, export.as_deref()).await
            }
        }
    };
    result
}

fn uncertain_pairing(core: &Core, command: &Command, id: &str, host: &str) -> CliOutcome {
    let mut outcome = CliOutcome::local_failure_with_diagnostic(
        command,
        "unknown",
        format!(
            "Connection to Host {} is uncertain. Run `whalerein operation recover {id}`.",
            sanitize_field(host)
        ),
        7,
        core.diagnostic_id(),
    );
    outcome.data = Some(json!({"operation_id": id, "host_id": host, "state": "uncertain"}));
    outcome
}

fn uncertain_send(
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

/// Wire-ready next-step commands for the evidenced pending-input kinds.
///
/// Only the kinds the Source proved are shown. Approval and question commands
/// are scoped to the original Host and session and safely quoted.
fn send_input_commands(target: &SessionKey, kinds: &[InputKind]) -> Vec<String> {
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

fn read_message_input(
    text: &str,
    stdin: bool,
    file: Option<&std::path::Path>,
) -> Result<String, CoreError> {
    let input: Box<dyn Read> = match (stdin, file) {
        (true, _) => Box::new(std::io::stdin().lock()),
        (_, Some(path)) => Box::new(
            std::fs::File::open(path)
                .map_err(|_| CoreError::InvalidInput("Could not open the message file.".into()))?,
        ),
        _ => return Ok(text.to_owned()),
    };
    const MAX_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;
    let mut message = String::new();
    input
        .take(MAX_MESSAGE_BYTES + 1)
        .read_to_string(&mut message)
        .map_err(|_| CoreError::InvalidInput("Could not read a UTF-8 message.".into()))?;
    if message.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(CoreError::InvalidInput(
            "Message input exceeds 16 MiB.".into(),
        ));
    }
    Ok(message)
}

fn send_followup_data(
    operation: &whalerein_core::api::SendOperation,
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

fn send_followup_human(
    operation: &whalerein_core::api::SendOperation,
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

async fn render_send(
    core: &Core,
    command: &Command,
    operation: whalerein_core::api::SendOperation,
    detach: bool,
    budget: Option<Duration>,
    show_reasoning: bool,
) -> Result<CliOutcome, CoreError> {
    let mut data = json!({
        "operation_id": &operation.operation_id,
        "target": &operation.target,
        "receipt": &operation.receipt,
    });
    if detach {
        data["state"] = json!("submission");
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
    data["receipt"] = json!(core.send_operation(&operation.operation_id)?.receipt);
    let follow_data = send_followup_data(&operation, &follow, show_reasoning);
    for (key, value) in follow_data.as_object().into_iter().flatten() {
        data[key] = value.clone();
    }
    let human = send_followup_human(&operation, &follow, show_reasoning);
    Ok(CliOutcome::success(command, data, human))
}

fn display_name(explicit: Option<&str>) -> String {
    match explicit.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => computer_name(),
    }
}

fn computer_name() -> String {
    macos_computer_name()
        .or_else(hostname_name)
        .unwrap_or_default()
}

fn macos_computer_name() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        command_stdout("scutil", &["--get", "ComputerName"])
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn hostname_name() -> Option<String> {
    command_stdout("hostname", &[])
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8(output.stdout).ok()?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Longest preview fragment the interactive prompt will show. Core already
/// bounds these fields; the CLI repeats the bound so a future caller cannot
/// turn the terminal prompt into an unbounded stream.
const MAX_PAIRING_PREVIEW_CHARS: usize = 120;

fn pairing_preview_field(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_PAIRING_PREVIEW_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Human label for the advisory pre-pair directory preview.
///
/// The preview is decoration only: it is printed, never used for trust or a
/// prompt decision. Both fields empty means no extra line at all.
fn pairing_host_preview(prompt: &PairingPrompt) -> Option<String> {
    let display_name = pairing_preview_field(&prompt.display_name);
    let os_family = pairing_preview_field(&prompt.os_family);
    match (display_name.is_empty(), os_family.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("Host: {display_name}")),
        (true, false) => Some(format!("Host: {os_family}")),
        (false, false) => Some(format!("Host: {display_name} ({os_family})")),
    }
}

fn pairing_prompt_lines(prompt: &PairingPrompt) -> Vec<String> {
    let mut lines = Vec::with_capacity(4);
    if let Some(preview) = pairing_host_preview(prompt) {
        lines.push(preview);
    }
    lines.push(format!("Host ID: {}", prompt.host_id));
    lines.push(format!("Access: {}", prompt.access_url));
    lines.push(format!("Fingerprint: {}", prompt.fingerprint_display));
    lines
}

async fn pair(
    core: &Core,
    command: &Command,
    cli: &Execution,
    uri: &str,
    fingerprint: Option<&str>,
    name: Option<&str>,
) -> Result<CliOutcome, CoreError> {
    // `-` reads the invitation from standard input so the one-time token never
    // appears in argv, `ps` output or shell history. Surrounding whitespace is
    // removed; the Core parser validates and bounds the value.
    let uri_owned;
    let uri = if uri == "-" {
        let mut text = String::new();
        std::io::stdin()
            .take(16_385)
            .read_to_string(&mut text)
            .map_err(|_| {
                CoreError::InvalidInput("pairing URI could not be read from standard input".into())
            })?;
        if text.len() > 16_384 {
            return Err(CoreError::InvalidInput(
                "invitation exceeds the input limit".into(),
            ));
        }
        uri_owned = text.trim().to_owned();
        if uri_owned.is_empty() {
            return Ok(CliOutcome::local_failure(
                command,
                "invalid_argument",
                "standard input did not contain a pairing URI",
                2,
            ));
        }
        uri_owned.as_str()
    } else {
        uri
    };
    // Reject a malformed pin locally: sending it to the Host would surface as a
    // fingerprint mismatch (or a transport error) and mislead the MITM check.
    let fingerprint = match fingerprint {
        Some(value) => match parse_fingerprint(value) {
            Ok(fingerprint) => Some(fingerprint),
            Err(error) => {
                return Ok(CliOutcome::local_failure(
                    command,
                    error.code.as_str(),
                    error.message,
                    2,
                ))
            }
        },
        None => None,
    };
    let interactive = std::io::stdin().is_terminal();
    if !cli.yes && fingerprint.is_none() && !interactive {
        return Ok(CliOutcome::local_failure(
            command,
            "invalid_argument",
            "non-interactive pairing requires --yes or --fingerprint",
            2,
        ));
    }
    let expected = fingerprint;
    let yes = cli.yes;
    let json = cli.json;
    let decision = move |prompt: &whalerein_core::api::PairingPrompt| {
        let decision = if let Some(expected) = &expected {
            PairingDecision::expect(expected.clone())
        } else if yes {
            PairingDecision::approve()
        } else {
            for line in pairing_prompt_lines(prompt) {
                eprintln!("{line}");
            }
            if !prompt_yes_no("Pair with this host?") {
                return PairingDecision::reject();
            }
            PairingDecision::approve()
        };
        if !json {
            eprintln!("Waiting for the Hub owner to approve this device.");
        }
        decision
    };
    match core
        .connect_standalone_as(uri, decision, &display_name(name))
        .await
    {
        Ok(outcome) => {
            let data = serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}));
            finish_host_connect(
                core,
                command,
                cli,
                &outcome.host_id,
                data,
                HOST_CONNECT_TIMEOUT,
            )
            .await
        }
        Err(error) => Err(error),
    }
}

const HOST_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

async fn finish_host_connect(
    core: &Core,
    command: &Command,
    cli: &Execution,
    host_id: &str,
    mut data: serde_json::Value,
    timeout: Duration,
) -> Result<CliOutcome, CoreError> {
    if !cli.json {
        let _ = crate::stream::to_stderr(b"Connecting to Hub...\n");
    }
    match core.await_paired_host_ready(host_id, timeout).await {
        Ok(()) => {
            data["mqtt_ready"] = json!(true);
            Ok(CliOutcome::success(
                command,
                data,
                format!(
                    "Connected Host {}. Run `whalerein agent list`.\n",
                    sanitize_field(host_id)
                ),
            ))
        }
        Err(error @ (CoreError::Timeout | CoreError::Unavailable(_) | CoreError::HostOffline)) => {
            let timeout = matches!(error, CoreError::Timeout);
            let mut outcome = core_error_outcome(command, error);
            if let Some(error) = outcome.error.as_mut() {
                error.diagnostic_id = Some(core.diagnostic_id().to_owned());
                let _ = core.save_failure(&error.code);
            }
            if let Some(error) = outcome.error.as_mut() {
                let status = if timeout {
                    "the connection timed out"
                } else {
                    "the connection is unavailable"
                };
                error.message = format!(
                    "Host {} is paired, but {status}. Retry `whalerein host connect {}`.",
                    sanitize_field(host_id),
                    sanitize_field(host_id),
                );
            }
            data["mqtt_ready"] = json!(false);
            data["paired"] = json!(true);
            outcome.data = Some(data);
            Ok(outcome)
        }
        Err(error) => Err(error),
    }
}

/// Render one typed observation event for `tail`.
///
/// JSON keeps the existing `whalerein/client/v1` envelope and adds the resolved
/// session to the typed event. The human renderer owns terminal boundaries
/// only; Core owns preview ordering and completion.
fn render_tail_event(
    json_output: bool,
    renderer: &mut TailRenderer,
    key: &SessionKey,
    update: &ViewUpdate,
    show_reasoning: bool,
) -> String {
    if json_output {
        let Some(mut value) = tail_event_json(update, show_reasoning) else {
            // Hidden reasoning never enters default JSON.
            return String::new();
        };
        value["data"]["event"]["session"] =
            json!({"host_id": key.host_id, "session_id": key.session_id});
        format!("{}\n", serde_json::to_string(&value).unwrap_or_default())
    } else {
        renderer.render(update)
    }
}

/// Classify one CLI operation for the typed request fact. Only the request
/// kind matters here; the opaque token joins the invoke and terminal records
/// inside this processor lifetime.
#[cfg(any(test, feature = "bench"))]
fn cli_request_identity(bench: &BenchContext, command: &Command) -> (RequestKind, String) {
    let raw = match command {
        Command::Send {
            operation_id: Some(id),
            ..
        } => format!("send:{id}"),
        _ => format!("{}:{}", command.name(), command.session_id().unwrap_or("-")),
    };
    let kind = match command.name() {
        "session.history" | "session.download" | "session.show" => RequestKind::History,
        "session.send"
        | "session.interrupt"
        | "session.approval.approve"
        | "session.approval.reject"
        | "session.question.answer"
        | "session.question.cancel"
        | "session.create"
        | "session.fork"
        | "session.queue"
        | "session.model.set"
        | "operation.recover" => RequestKind::Command,
        _ => RequestKind::Query,
    };
    (
        kind,
        bench.token(whalerein_core::api::bench::TokenDomain::Request, &raw),
    )
}

#[cfg(any(test, feature = "bench"))]
fn cli_request_outcome(result: &Result<CliOutcome, CoreError>) -> CommandOutcome {
    match result {
        Ok(_) => CommandOutcome::Ok,
        Err(CoreError::Timeout) => CommandOutcome::Timeout,
        Err(error) if error.code() == "expired" => CommandOutcome::Expired,
        Err(_) => CommandOutcome::Error,
    }
}

#[allow(clippy::too_many_arguments)]
async fn tail(
    core: &Core,
    command: &Command,
    cli: &Execution,
    key: &SessionKey,
    once: bool,
    timeout: Option<Duration>,
    output: &mut (impl std::io::Write + Send),
    #[cfg(any(test, feature = "bench"))] bench: &BenchContext,
) -> Result<CliOutcome, CoreError> {
    let json_output = cli.json;
    let show_reasoning = cli.show_reasoning;
    let session = key.session_id.as_str();
    let mut renderer = TailRenderer::new(show_reasoning);
    let mut visible = false;
    let mut closed = false;
    let mut stopped = false;
    let mut attached = false;
    let mut emitted = 0u64;
    // Keep the live stream independent of a full history replay.
    let interests = ObservationInterests::conversation().with_recent_history(100, 256 * 1024);
    let mut observation = core
        .observe_session(key, interests, Cancellation::new())
        .await?;
    if !json_output {
        let _ = crate::stream::to_stderr(b"Connecting to session watch...\n");
    }
    #[cfg(any(test, feature = "bench"))]
    let stamps = crate::bench::WriteStamps::new(Arc::new(bench.clone()));
    let operation = async {
        while let Some(event) = observation.next_event().await {
            #[cfg(any(test, feature = "bench"))]
            let delivery = event.delivery;
            #[cfg(any(test, feature = "bench"))]
            let preview_range = event.preview_range;
            let SessionEventPayload::Conversation(update) = event.payload else {
                continue;
            };
            if !attached && matches!(update, ViewUpdate::State(_)) {
                attached = true;
                if !json_output {
                    let _ = crate::stream::to_stderr(b"Watching for new session output.\n");
                }
            }
            if matches!(
                update,
                ViewUpdate::Preview { .. }
                    | ViewUpdate::Message { .. }
                    | ViewUpdate::AttemptEnded { .. }
            ) {
                emitted += 1;
            }
            let text = render_tail_event(json_output, &mut renderer, key, &update, show_reasoning);
            visible |= is_tail_output(&update, show_reasoning);
            if text.is_empty() {
                continue;
            }
            // The success stamp is taken only after `write_all` and its flush
            // succeed. A partial or failed write carries no success stamp.
            #[cfg(any(test, feature = "bench"))]
            let (written, bytes) = crate::stream::write_all_counted(output, text.as_bytes());
            #[cfg(any(test, feature = "bench"))]
            stamps.stamp(
                delivery,
                preview_range.as_ref(),
                bytes,
                crate::bench::outcome_for(&written, bytes, text.len()),
            );
            #[cfg(not(any(test, feature = "bench")))]
            let written = crate::stream::write_all(output, text.as_bytes());
            match written {
                Ok(()) => {
                    if once && visible {
                        stopped = true;
                        observation.close().await;
                        break;
                    }
                }
                Err(failure) if failure.is_closed() => {
                    // The consumer closed the pipe (`tail | head -1`): stop the
                    // stream cleanly instead of panicking on the next write.
                    closed = true;
                    stopped = true;
                    observation.close().await;
                    break;
                }
                Err(_) => {
                    stopped = true;
                    observation.close().await;
                    break;
                }
            }
        }
    };
    let finished = match timeout {
        Some(limit) => tokio::time::timeout(limit, operation).await.is_ok(),
        None => {
            operation.await;
            true
        }
    };
    if !finished {
        observation.close().await;
    }
    if closed {
        return Ok(CliOutcome::success(
            command,
            json!({ "session_id": session, "events": 0, "closed": true }),
            String::new(),
        ));
    }
    if !json_output {
        let tail = renderer.finish_line();
        let _ = crate::stream::write_all(output, tail.as_bytes());
    }
    if !finished && emitted == 0 {
        // An explicit watch deadline is a clean stop for a streaming watch.
        // `--once` still reports timeout because it promised one visible
        // output; a terminal observation error is fatal either way.
        if once {
            return Err(observation
                .take_terminal_error()
                .or_else(|| observation.take_last_error())
                .unwrap_or(CoreError::Timeout));
        }
        if let Some(error) = observation.take_terminal_error() {
            return Err(error);
        }
    }
    if finished && !stopped {
        // Core owns reconnect. An observation that ends before the caller's
        // deadline or a consumer stop is terminal; surface its specific fatal
        // cause (revoked, not paired, unsupported, ...) rather than a generic
        // unavailable result.
        if let Some(error) = observation.take_terminal_error() {
            return Err(error);
        }
        return Err(CoreError::Unavailable("session observation ended".into()));
    }
    if once && !visible {
        return Err(CoreError::Timeout);
    }
    Ok(CliOutcome::success(
        command,
        json!({ "session_id": session, "events": emitted }),
        String::new(),
    ))
}

async fn doctor(
    core: &Core,
    command: &Command,
    cli: &Execution,
    export: Option<&std::path::Path>,
) -> Result<CliOutcome, CoreError> {
    // An explicit export destination is caller input: refuse an unsafe target
    // before any Host read so a missing or degraded Host cannot mask it.
    let export = match export {
        Some(path) => match core.diagnostic_export_target(path) {
            Ok(target) => Some((path, target)),
            Err(error) => return Ok(export_failure(command, error)),
        },
        None => None,
    };
    // The Host owns the runtime facts, but its absence must not make local
    // diagnostics unavailable. Ask the resolvable Host for one canonical
    // capture; when no authorized, paired or unambiguous default Host is
    // available, fall back to the local-only capture with the runtime section
    // unavailable. An explicit `--host` is caller intent, not a missing
    // default: an unauthorized, unknown or unanswerable explicit Host is an
    // error and writes nothing.
    let explicit_host = cli.host.is_some();
    let snapshot = match core.resolve_operation_host(cli.host.as_deref()).await {
        Ok(host) => core.diagnostics_snapshot_for_host(&host).await?,
        Err(error) if !explicit_host && doctor_can_degrade_without_host(&error) => {
            core.diagnostics_snapshot()?
        }
        Err(error) => return Err(error),
    };
    match export {
        Some((path, target)) => {
            let mode = match export_consent(
                command,
                cli.yes,
                std::io::stdin().is_terminal(),
                target,
                prompt_yes_no,
            ) {
                Ok(mode) => mode,
                Err(outcome) => return Ok(outcome),
            };
            // The manifest fields and redactions are the only explanation; they
            // belong to the envelope, never to stderr, so `--json` keeps the
            // stream separation scripts rely on.
            let manifest = match core.write_diagnostics_snapshot(&snapshot, path, mode) {
                Ok(manifest) => manifest,
                Err(error) => return Ok(export_failure(command, error)),
            };
            Ok(CliOutcome::success(
                command,
                manifest_data(&manifest),
                render_manifest(&manifest),
            ))
        }
        None => {
            // The preview is the captured document's bounded summary; it has no
            // file or upload side effect and is not a second report builder.
            Ok(CliOutcome::success(
                command,
                snapshot_data(&snapshot),
                render_snapshot(&snapshot),
            ))
        }
    }
}

/// Whether a failed default-Host resolution may degrade to a local capture.
///
/// A missing or expired pairing, a revoked device, an unreachable or incomplete
/// directory, a stale or unauthorized default Host and an ambiguous multi-Host
/// directory all mean a runtime snapshot cannot be named without an explicit
/// selection. Local disk facts are still useful and must be captured. This
/// predicate is consulted only when the caller did not pass `--host`: an
/// explicit Host that is unauthorized or unknown is `not_found`/`unauthorized`,
/// and one that cannot answer is `unavailable`. A malformed local
/// configuration, an invalid argument or an internal failure is never a
/// degraded-Host condition.
fn doctor_can_degrade_without_host(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::NotPaired
            | CoreError::NotFound(_)
            | CoreError::Unavailable(_)
            | CoreError::Timeout
            | CoreError::HostOffline
            | CoreError::Conflict(_)
            | CoreError::Unauthorized
            | CoreError::AuthenticationRequired
            | CoreError::AuthorizationExpired
            | CoreError::Revoked
            | CoreError::RevokedRetentionUnverified
            | CoreError::AuthorityClosed(_)
            | CoreError::Api { code: None, .. }
    ) || matches!(error, CoreError::Api { .. } if error.code() == "unavailable")
}

/// Decide whether a diagnostic destination may be created or replaced.
///
/// A new path needs no confirmation in terminal or noninteractive use. An
/// existing regular file needs affirmative consent: `--yes`, or an explicit
/// prompt answer on a terminal. A noninteractive invocation without `--yes`
/// refuses before any write, and a negative answer preserves the file.
#[allow(clippy::result_large_err)]
fn export_consent(
    command: &Command,
    yes: bool,
    interactive: bool,
    target: DiagnosticExportTarget,
    mut prompt: impl FnMut(&str) -> bool,
) -> Result<DiagnosticExportMode, CliOutcome> {
    match target {
        DiagnosticExportTarget::New => Ok(DiagnosticExportMode::CreateNew),
        DiagnosticExportTarget::ExistingRegularFile => {
            match destructive_decision(yes, interactive) {
                DestructiveDecision::Proceed => Ok(DiagnosticExportMode::ReplaceExisting),
                DestructiveDecision::RefuseNonInteractive => Err(CliOutcome::local_failure(
                    command,
                    "invalid_argument",
                    "Overwriting an existing diagnostic file requires affirmative consent. Re-run with --yes in non-interactive mode; nothing was overwritten.",
                    2,
                )),
                DestructiveDecision::Ask => {
                    if prompt("Overwrite the existing diagnostic file?") {
                        Ok(DiagnosticExportMode::ReplaceExisting)
                    } else {
                        Err(CliOutcome::local_failure(
                            command,
                            "cancelled",
                            "cancelled by the user; the existing diagnostic file was preserved",
                            2,
                        ))
                    }
                }
            }
        }
    }
}

/// Local write failures state whether anything was replaced.
fn export_failure(command: &Command, error: CoreError) -> CliOutcome {
    let code = error.code();
    let exit = error.exit_code();
    let message = match &error {
        CoreError::InvalidInput(message) => {
            format!("{message}; nothing was written")
        }
        CoreError::Conflict(message) => {
            format!("{message}; choose a new path or confirm replacement")
        }
        CoreError::Internal(_) => {
            "the diagnostic file could not be written; any existing file was preserved".into()
        }
        _ => error.to_string(),
    };
    CliOutcome::local_failure(command, code, message, exit)
}

/// Decision for a destructive command, factored out so a unit test never needs
/// a terminal or stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveDecision {
    Proceed,
    RefuseNonInteractive,
    Ask,
}

pub fn destructive_decision(yes: bool, interactive: bool) -> DestructiveDecision {
    if yes {
        DestructiveDecision::Proceed
    } else if interactive {
        DestructiveDecision::Ask
    } else {
        DestructiveDecision::RefuseNonInteractive
    }
}

/// Enforce the destructive-command contract.
///
/// `--yes` is the only non-interactive consent. On a TTY the user is asked and
/// the default answer is "no". Nothing destructive happens before this returns.
#[allow(clippy::result_large_err)]
fn require_destructive_confirmation(
    command: &Command,
    cli: &Execution,
    prompt: &str,
) -> Result<(), CliOutcome> {
    match destructive_decision(cli.yes, !cli.json && std::io::stdin().is_terminal()) {
        DestructiveDecision::Proceed => Ok(()),
        DestructiveDecision::RefuseNonInteractive => Err(CliOutcome::local_failure(
            command,
            "invalid_argument",
            format!("{prompt} Re-run with --yes in non-interactive mode."),
            2,
        )),
        DestructiveDecision::Ask => {
            if prompt_yes_no(prompt) {
                Ok(())
            } else {
                Err(CliOutcome::local_failure(
                    command,
                    "cancelled",
                    "cancelled by the user; nothing was changed",
                    2,
                ))
            }
        }
    }
}

/// Normalize `--fingerprint` before any network call.
///
/// The pin is SHA-256 hex; display grouping (ASCII whitespace, `:` or `-`) and
/// an optional `sha256:` prefix are accepted. The invalid value is never echoed
/// because a mistyped pin may itself be pasted key material.
pub fn parse_fingerprint(value: &str) -> Result<String, CliError> {
    let value = value.strip_prefix("sha256:").unwrap_or(value);
    if !value.chars().all(|character| {
        character.is_ascii_hexdigit()
            || character.is_ascii_whitespace()
            || matches!(character, ':' | '-')
    }) {
        return Err(CliError::new(
            "invalid_argument",
            "fingerprint must be 64 hex characters (spaces, ':' or '-' may group them)",
        ));
    }
    let normalized: String = value
        .chars()
        .filter(|character| character.is_ascii_hexdigit())
        .map(|character| character.to_ascii_lowercase())
        .collect();
    if normalized.len() != 64 {
        return Err(CliError::new(
            "invalid_argument",
            "fingerprint must be exactly 64 hex characters (32 bytes)",
        ));
    }
    Ok(normalized)
}

fn prompt_yes_no(prompt: &str) -> bool {
    prompt_line(&format!("{prompt} [y/N]"))
        .is_some_and(|line| matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

#[cfg(unix)]
fn prompt_line(prompt: &str) -> Option<String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};

    // A blocking stdin read cannot observe the async signal handler, so a
    // Ctrl-C at the prompt would otherwise hang forever. Install a temporary
    // synchronous handler, poll stdin with a bounded timeout and treat SIGINT
    // as a refusal (the safe default). The previous disposition is restored so
    // the rest of the command keeps the normal cancellation contract.
    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    extern "C" fn mark_interrupted(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }

    eprint!("{prompt} ");
    let _ = std::io::stderr().flush();

    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = mark_interrupted as *const () as usize;
    action.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
    }
    let mut previous_int: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut previous_term: libc::sigaction = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigaction(libc::SIGINT, &action, &mut previous_int);
        libc::sigaction(libc::SIGTERM, &action, &mut previous_term);
    }

    let answer = loop {
        if INTERRUPTED.swap(false, Ordering::SeqCst) {
            break None;
        }
        let mut descriptor = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 200) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break None;
        }
        if ready == 0 {
            continue;
        }
        let mut line = String::new();
        break match std::io::stdin().read_line(&mut line) {
            Ok(count) if count > 0 => Some(line),
            _ => None,
        };
    };

    unsafe {
        libc::sigaction(libc::SIGINT, &previous_int, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &previous_term, std::ptr::null_mut());
    }
    answer
}

#[cfg(not(unix))]
fn prompt_line(prompt: &str) -> Option<String> {
    use std::io::Write;
    eprint!("{prompt} ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(count) if count > 0 => Some(line),
        _ => None,
    }
}

enum OpenAnswerWait {
    Finished(
        Box<whalerein_core::api::CoreResult<whalerein_core::api::CommandHandle>>,
        bool,
    ),
    CancellationRequested,
    CancellationUnconfirmed,
}

async fn wait_open_answer<A, I, C, F>(
    answer: A,
    interrupt: I,
    mut cancel: C,
    timeout: Duration,
    retry: Duration,
) -> OpenAnswerWait
where
    A: std::future::Future<
        Output = whalerein_core::api::CoreResult<whalerein_core::api::CommandHandle>,
    >,
    I: std::future::Future<Output = ()>,
    C: FnMut() -> F,
    F: std::future::Future<Output = whalerein_core::api::CoreResult<bool>>,
{
    tokio::pin!(answer);
    tokio::select! {
        result = &mut answer => OpenAnswerWait::Finished(Box::new(result), false),
        _ = interrupt => {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                tokio::select! {
                    result = &mut answer => return OpenAnswerWait::Finished(Box::new(result), true),
                    cancellation = cancel() => {
                        if matches!(cancellation, Ok(true)) { return OpenAnswerWait::CancellationRequested; }
                    },
                    _ = tokio::time::sleep_until(deadline) => return OpenAnswerWait::CancellationUnconfirmed,
                }
                tokio::select! {
                    result = &mut answer => return OpenAnswerWait::Finished(Box::new(result), true),
                    _ = tokio::time::sleep(retry) => {},
                    _ = tokio::time::sleep_until(deadline) => return OpenAnswerWait::CancellationUnconfirmed,
                }
            }
        },
    }
}

fn parse_digest(value: &str) -> Result<Vec<u8>, CliError> {
    let value = value.strip_prefix("sha256:").unwrap_or(value);
    // Digest display grouping allows ASCII whitespace, colons, and hyphens only.
    if !value
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c.is_ascii_whitespace() || matches!(c, ':' | '-'))
    {
        return Err(CliError::new(
            "invalid_argument",
            "digest contains an invalid character",
        ));
    }
    let normalized: String = value.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if normalized.len() != 64 {
        return Err(CliError::new(
            "invalid_argument",
            "digest must be a 32-byte SHA-256 value in hex",
        ));
    }
    hex::decode(normalized)
        .map_err(|_| CliError::new("invalid_argument", "digest is not valid hex"))
}

fn prompt_question_answers(
    batch: &whalerein_core::api::QuestionBatchInfo,
) -> Result<Vec<whalerein_core::api::QuestionAnswer>, CoreError> {
    let mut answers = Vec::new();
    for item in &batch.questions {
        eprint!("{}", crate::output::render_question_item(item));
        let prompt = if item.options.is_empty() {
            "Your answer:"
        } else if item.multi_select {
            "Enter option numbers separated by commas, or prefix a written answer with text:"
        } else {
            "Enter an option number, or prefix a written answer with text:"
        };
        loop {
            let line = prompt_line(prompt).ok_or(CoreError::Cancelled)?;
            if let Some(answer) = parse_question_choice(item, line.trim()) {
                answers.push(answer);
                break;
            }
            eprintln!("Enter a valid answer, or press Ctrl-C to cancel.");
        }
    }
    Ok(answers)
}

fn parse_question_choice(
    item: &whalerein_core::api::QuestionItemInfo,
    line: &str,
) -> Option<whalerein_core::api::QuestionAnswer> {
    use whalerein_core::api::QuestionAnswer;

    let custom = if item.options.is_empty() {
        Some(line)
    } else {
        line.strip_prefix("text:").map(str::trim)
    };
    if let Some(text) = custom {
        return (!text.is_empty()).then(|| QuestionAnswer {
            id: item.id.clone(),
            selected: Vec::new(),
            custom: Some(text.into()),
        });
    }
    let mut selected = Vec::new();
    for choice in line.split(',') {
        let index = choice.trim().parse::<usize>().ok()?.checked_sub(1)?;
        let label = &item.options.get(index)?.label;
        if selected.contains(label) {
            return None;
        }
        selected.push(label.clone());
    }
    (item.multi_select || selected.len() == 1).then(|| QuestionAnswer {
        id: item.id.clone(),
        selected,
        custom: None,
    })
}

fn read_question_answers(
    path: &std::path::Path,
) -> Result<Vec<whalerein_core::api::QuestionAnswer>, CliError> {
    #[derive(serde::Deserialize)]
    struct Input {
        answers: Vec<whalerein_core::api::QuestionAnswer>,
    }
    let mut text = String::new();
    let result = if path == std::path::Path::new("-") {
        std::io::stdin()
            .take(1024 * 1024 + 1)
            .read_to_string(&mut text)
    } else {
        std::fs::File::open(path)
            .and_then(|file| file.take(1024 * 1024 + 1).read_to_string(&mut text))
    };
    result.map_err(|_| CliError::new("invalid_argument", "could not read answer input"))?;
    if text.len() > 1024 * 1024 {
        return Err(CliError::new(
            "invalid_argument",
            "answer input exceeds 1 MiB",
        ));
    }
    serde_json::from_str::<Input>(&text)
        .map(|input| input.answers)
        .map_err(|_| CliError::new("invalid_argument", "invalid structured answer input"))
}

/// Local `unknown` outcome that stays forensically traceable.
///
/// The bounded diagnostic history is written as well so a later
/// `doctor --export` can explain what was not observed.
fn unknown_outcome(core: &Core, command: &Command, message: String) -> CliOutcome {
    let _ = core.save_failure("unknown");
    CliOutcome::local_failure_with_diagnostic(command, "unknown", message, 7, core.diagnostic_id())
}

/// Phases the source accepts an answer for. Everything else is an input
/// problem and must never be reported as stale source data (QMQ-04).
fn question_phase_answerable(phase: &str) -> bool {
    matches!(phase, "QUESTION_OPEN" | "QUESTION_CONTINUED")
}

fn validate_requested_question_phase(phase: &str) -> Result<(), CoreError> {
    if question_phase_answerable(phase) {
        return Ok(());
    }
    if matches!(
        phase,
        "QUESTION_REPLY_QUEUED" | "QUESTION_SETTLED" | "QUESTION_PHASE_UNSPECIFIED"
    ) {
        return Err(CoreError::InvalidInput(format!(
            "question phase {phase} is not answerable; only QUESTION_OPEN and QUESTION_CONTINUED accept an answer"
        )));
    }
    Err(CoreError::InvalidInput(
        "unknown question phase; expected QUESTION_OPEN or QUESTION_CONTINUED".into(),
    ))
}

fn validate_source_question_phase(phase: &str) -> Result<(), CoreError> {
    if question_phase_answerable(phase) {
        return Ok(());
    }
    Err(CoreError::InvalidInput(format!(
        "the current question phase {phase} is not answerable; wait for the next question or refresh"
    )))
}

/// Point a failed cancellation at a real pending request or state that the
/// supplied command id cannot be recovered (QMQ-05).
fn question_cancel_guidance(core: &Core, command_id: &str) -> String {
    question_cancel_message(command_id, &pending_commands(core))
}

fn question_cancel_message(
    command_id: &str,
    pending: &[whalerein_core::api::PendingCommand],
) -> String {
    if let Some(command) = pending.iter().find(|item| item.command_id == command_id) {
        return format!(
            "No active open answer matches command {} (request {}). It may have completed already; recover its result with `whalerein operation recover {}`.\n",
            sanitize_field(&command.command_id),
            sanitize_field(&command.request_id),
            sanitize_field(&command.request_id)
        );
    }
    let candidates: Vec<String> = pending
        .iter()
        .take(3)
        .map(|item| {
            format!(
                "{} (request {})",
                sanitize_field(&item.command_id),
                sanitize_field(&item.request_id)
            )
        })
        .collect();
    if candidates.is_empty() {
        format!(
            "No pending command matches {}; a mistyped command id cannot be recovered. Run `whalerein operation list` to list accepted commands.\n",
            sanitize_field(command_id)
        )
    } else {
        format!(
            "No pending command matches {}; a mistyped command id cannot be recovered. Pending commands: {}.\n",
            sanitize_field(command_id),
            candidates.join(", ")
        )
    }
}

/// The requested selection is already the effective next model. Sending it
/// again would only create a second indistinguishable pending command
/// (QMQ-10).
fn model_selection_matches(
    current: &SessionModel,
    provider: &str,
    model: &str,
    effort: Option<&str>,
) -> bool {
    current.next.as_ref().is_some_and(|choice| {
        choice.provider == provider
            && choice.model == model
            && choice.effort.as_deref().unwrap_or("") == effort.unwrap_or("")
    })
}

#[cfg(test)]
mod qmq_cli_tests;

#[cfg(test)]
mod instance_command_tests;

#[cfg(test)]
mod coverage_tests;

#[cfg(test)]
mod coverage_paths_tests;

#[cfg(test)]
mod session_observation_cli_tests;

#[cfg(test)]
mod history_send_cli_tests;

#[cfg(test)]
mod download_cli_tests;

#[cfg(test)]
mod pairing_prompt_cli_tests;
