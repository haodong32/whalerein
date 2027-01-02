//! Command execution. All protocol behavior lives in `whalerein-core`.

use std::io::{IsTerminal, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::CommandFactory;
use serde_json::json;
#[cfg(any(test, feature = "bench"))]
use whalerein_core::api::bench::{
    BenchContext, BenchEvent, CliRequestStage, CommandOutcome, Producer, RequestKind,
};
#[cfg(test)]
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::{
    AttachmentLimits, AttachmentReference, Cancellation, ClientService, CreateSessionInput,
    DiagnosticContext, DiagnosticExportMode, DiagnosticExportTarget, DownloadRequest,
    ObservationInterests, OnlineStatus, PairingDecision, PairingPrompt, PendingQueueAction,
    QuestionFreshness, SecretStore, SessionEventPayload, SessionInventoryRequest, SessionKey,
    SessionList, SessionListRequest, SessionModel, WaitObservation, WaitReason, WaitState,
};
use whalerein_core::conversation::{ApprovalState, RunPhase, ViewUpdate};
use whalerein_core::history::{HistoryPageRequest, MessageReference};
use whalerein_core::{Core, CoreError};

use crate::cli::{AppCommand, Cli, Command, ModelAction, QueueCommand};
use crate::diagnostics::CliDiagnosticSink;
use crate::output::{
    approval_data, command_data, core_error_outcome, core_error_outcome_for, download_data,
    filter_sessions_by_state, history_message_data, history_page_data, host_connection_data,
    hosts_data, is_tail_output, lifecycle_error_code, lifecycle_exit_code, manifest_data,
    render_agent, render_agents, render_approval, render_approvals, render_command,
    render_download, render_history_message, render_history_page, render_host_status, render_hosts,
    render_lifecycle_outcome, render_manifest, render_models, render_pair, render_pairing_history,
    render_questions, render_queue, render_session_model, render_sessions, render_snapshot,
    retain_visible_sessions, sanitize_field, sessions_data, snapshot_data, tail_event_json,
    CliError, CliOutcome, DownloadProgressRenderer, TailRenderer,
};
use crate::session_target::{self, PageMatch, SessionInputError};
use crate::signal::{
    read_stdin_bounded, read_stdin_bounded_interruptible, signal_pending, StdinReadError,
};

mod send;
use send::{render_send, uncertain_send};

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

fn log_target_resolution(
    diagnostics: &CliDiagnosticSink,
    core: &Core,
    target: &'static str,
    failed_code: Option<&str>,
) {
    diagnostics.cli_event(core.diagnostic_id(), || {
        json!({
            "event": "target_resolved",
            "target": target,
            "outcome": if failed_code.is_some() { "failed" } else { "succeeded" },
            "code": failed_code,
        })
    });
}

/// Why one session selector could not produce a Host-qualified key.
///
/// Prefix failures are local argument/domain results, not Core failures: they
/// reuse the documented `invalid_argument` (exit 2) and `not_found` (exit 3)
/// bands instead of inventing a parallel outcome path.
#[derive(Debug)]
enum SessionResolveError {
    Core(CoreError),
    Local {
        code: &'static str,
        message: String,
        exit: u8,
    },
}

impl From<CoreError> for SessionResolveError {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

impl SessionResolveError {
    fn code(&self) -> &'static str {
        match self {
            Self::Core(error) => error.code(),
            Self::Local { code, .. } => code,
        }
    }

    fn into_outcome(self, command: &Command) -> CliOutcome {
        match self {
            Self::Core(error) => core_error_outcome(command, error),
            Self::Local {
                code,
                message,
                exit,
            } => CliOutcome::local_failure(command, code, message, exit),
        }
    }
}

/// Resolve the `<SESSION_ID>` positional into the one Host-qualified key.
///
/// An id that exactly matches the local inventory is already authoritative and
/// resolves with zero extra requests. Every other non-empty argument reads
/// exactly one bounded recent page so a short prefix expands on a cold
/// inventory too; a page miss, or a page that cannot be read, forwards the
/// literal argument, which keeps an older full id working even when it is
/// outside the recent page.
async fn resolve_session_target(
    core: &Core,
    cli: &Execution,
    argument: &str,
    deadline: Option<tokio::time::Instant>,
) -> Result<SessionKey, SessionResolveError> {
    let environment = std::env::var(session_target::SESSION_ENV).ok();
    let input = session_target::resolve_input(argument, environment.as_deref())
        .map_err(SessionResolveError::from_input)?;
    let host = core.resolve_operation_host(cli.host.as_deref()).await?;
    if input == session_target::SESSION_LATEST_PLACEHOLDER {
        // `@latest` is a local selector, never a Host session id. It resolves
        // against exactly one bounded recent page; an empty or unreadable page
        // is an explicit local `not_found` instead of forwarding the literal
        // placeholder to the Host.
        let page = read_recent_page(core, &host, deadline).await;
        if let Some(latest) = page
            .as_ref()
            .and_then(|page| session_target::select_latest_from_page(&page.sessions))
        {
            return Ok(core.operation_session_key(Some(&host), latest).await?);
        }
        return Err(SessionResolveError::Local {
            code: "not_found",
            message: session_target::latest_unresolved_message(&host),
            exit: 3,
        });
    }
    let known: Vec<String> = core
        .cached_sessions(&host)
        .unwrap_or_default()
        .into_iter()
        .map(|session| session.session_id)
        .collect();
    if !session_target::needs_inventory_page(&input, &known) {
        // The cache read above is local, so an exact known id stays at the
        // historical zero-extra-request cost.
        return Ok(core.operation_session_key(Some(&host), &input).await?);
    }
    let remaining =
        deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
    if !session_target::should_read_inventory_page(remaining) {
        // A very short observation window keeps its whole budget; prefix
        // expansion is skipped so a tight `--timeout` is not spent here.
        return Ok(core.operation_session_key(Some(&host), &input).await?);
    }
    match read_recent_page(core, &host, deadline).await {
        Some(page) => resolve_from_page(core, &host, &input, &page).await,
        // A page that fails or exhausts a very short command budget never turns
        // a valid full id into a resolution failure; the command's own Host
        // request remains the authority on whether the argument exists.
        None => Ok(core.operation_session_key(Some(&host), &input).await?),
    }
}

/// Result of racing one pre-dispatch step against the process interrupt.
enum Resolution<T> {
    Completed(T),
    Interrupted,
}

/// Race one pre-dispatch resolution read against SIGINT/SIGTERM.
///
/// Host and Session resolution perform authorized reads (a directory listing or
/// one bounded recent-page query) before dispatch. Awaiting those reads outside
/// the signal select would buffer Ctrl-C until the network call returns, up to
/// the Core request timeout. A signal before dispatch is still a signal before
/// submission, so the read is dropped and the caller reports the documented
/// local cancellation instead.
async fn resolution_or_interrupt<S, T>(
    signal: &mut std::pin::Pin<&mut S>,
    work: impl std::future::Future<Output = T>,
) -> Resolution<T>
where
    S: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        _ = signal.as_mut() => Resolution::Interrupted,
        value = work => Resolution::Completed(value),
    }
}

/// Report a signal that arrived while pre-dispatch resolution was in flight.
///
/// Resolution performs only authorized reads, so no request with an effect was
/// submitted; the command reports the documented local cancellation (exit 2)
/// before dispatch or any pending-command snapshot exists. Commands with a
/// dedicated pre-submission cancellation message keep it, so the outcome does
/// not depend on whether the interrupt landed during resolution or just after
/// dispatch started.
fn interrupted_before_dispatch(command: &Command) -> CliOutcome {
    match command {
        Command::Answer { .. } => CliOutcome::local_failure(
            command,
            "cancelled",
            "Question answer cancelled before submission.",
            2,
        ),
        Command::SessionDownload { .. } => {
            crate::output::core_error_outcome(command, CoreError::Cancelled)
        }
        _ => crate::signal::pre_submission_cancelled(command),
    }
}

impl SessionResolveError {
    fn from_input(error: SessionInputError) -> Self {
        Self::Local {
            code: "invalid_argument",
            message: error.message(),
            exit: 2,
        }
    }
}

/// Read exactly one bounded recent page, bounded by the command deadline.
///
/// A read that fails or exhausts the remaining budget yields `None` so the
/// caller can forward the literal argument. The page never paginates.
async fn read_recent_page(
    core: &Core,
    host: &str,
    deadline: Option<tokio::time::Instant>,
) -> Option<SessionList> {
    let request = SessionListRequest {
        host_id: host.to_owned(),
        instance_id: None,
        cursor: None,
        limit: session_target::PREFIX_PAGE_LIMIT,
        query: String::new(),
        include_archived: false,
        cwd: None,
    };
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, core.sessions_page(&request))
            .await
            .ok()?
            .ok(),
        None => core.sessions_page(&request).await.ok(),
    }
}

/// Match one already-read page: expand a match, name an ambiguity, or report a
/// miss so the caller forwards the literal argument.
async fn resolve_from_page(
    core: &Core,
    host: &str,
    argument: &str,
    page: &SessionList,
) -> Result<SessionKey, SessionResolveError> {
    match session_target::match_page(
        argument,
        page.sessions
            .iter()
            .map(|session| (session.session_id.as_str(), session.title.as_str())),
    ) {
        PageMatch::Resolved(session_id) => {
            Ok(core.operation_session_key(Some(host), &session_id).await?)
        }
        PageMatch::Ambiguous(candidates) => Err(SessionResolveError::Local {
            code: "invalid_argument",
            message: session_target::ambiguous_message(argument, &candidates),
            exit: 2,
        }),
        // The page cannot prove the argument is a prefix, so forward it rather
        // than turning a full id the page does not list into a false failure.
        PageMatch::Empty => Ok(core.operation_session_key(Some(host), argument).await?),
    }
}

/// Render one shell completion script without loading a profile or Host.
///
/// The script describes the parser that already accepted this invocation, so
/// it stays correct even when the environment has no credentials. `--json` is
/// rejected because the script owns stdout and mixing representations would be
/// ambiguous.
fn completion_outcome(command: &Command, shell: clap_complete::Shell, json: bool) -> CliOutcome {
    if json {
        return CliOutcome::local_failure(
            command,
            "invalid_argument",
            "--json is not supported with `completion`; the script is written to stdout as plain text",
            2,
        );
    }
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut Cli::command(), "whalerein", &mut script);
    CliOutcome::success(
        command,
        json!({"shell": shell.to_string(), "bytes": script.len()}),
        String::from_utf8_lossy(&script),
    )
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

/// Timeout observation for a `wait` that never got a Host wait slice (for
/// example because authorized-Host discovery already consumed the window).
///
/// The deadline stays charged to resolution, so the Host state was not read.
/// The placeholder state keeps the documented observation shape; the
/// additive `state_observed: false` marker tells scripts not to trust it as a
/// live snapshot. `reason: "timeout"` and the `--fail-on-timeout` exit policy
/// are identical to a Host-side timeout observation.
fn timed_out_observation(session_id: &str) -> WaitObservation {
    WaitObservation {
        session_id: session_id.to_owned(),
        reason: WaitReason::Timeout,
        state: WaitState {
            active: false,
            running: false,
            queue_available: false,
            pending_input: Vec::new(),
        },
    }
}

/// Project one wait observation into its CLI outcome, applying the
/// `--fail-on-timeout` policy shared by resolved and discovery-exhausted paths.
fn wait_outcome(
    command: &Command,
    observation: WaitObservation,
    state_observed: bool,
) -> CliOutcome {
    let fail_on_timeout = matches!(
        command,
        Command::Wait {
            fail_on_timeout: true,
            ..
        }
    );
    let mut data = serde_json::to_value(&observation).unwrap_or_else(|_| json!({}));
    data["state_observed"] = json!(state_observed);
    let mut outcome = CliOutcome::success(
        command,
        data,
        format!(
            "Session {}: {:?}\n",
            crate::output::sanitize_field(&observation.session_id),
            observation.reason
        ),
    );
    if fail_on_timeout && observation.reason == WaitReason::Timeout {
        // A timeout observation that is configured to fail is an error
        // envelope with data, matching `tail` instead of a bare non-zero exit
        // with `error: null`.
        outcome.exit = 7;
        outcome.error = Some(crate::output::CliError::new(
            "timeout",
            "wait deadline expired before the session settled",
        ));
    }
    outcome
}

/// Clean stop for a watch whose deadline was exhausted before a Host
/// observation could start. Mirrors `tail`: a streaming watch ends with zero
/// events (and `stop_reason: "timeout"` for `--until-idle`), while `--once`
/// still reports the timeout error it promised.
fn tail_timeout_outcome(command: &Command, session_id: &str, json_output: bool) -> CliOutcome {
    let Command::Tail {
        once, until_idle, ..
    } = command
    else {
        unreachable!("tail_timeout_outcome called for a non-watch command");
    };
    if *once {
        return core_error_outcome(command, CoreError::Timeout);
    }
    let mut data = json!({ "session_id": session_id, "events": 0 });
    if *until_idle {
        data["stop_reason"] = json!("timeout");
        if !json_output {
            let _ = crate::stream::to_stderr(
                format!("Session {}: timeout\n", sanitize_field(session_id)).as_bytes(),
            );
        }
    }
    CliOutcome::success(command, data, String::new())
}

/// Best-effort session id for an observation whose resolution never finished.
///
/// `-` resolves through `WHALEREIN_SESSION` like the normal selector; other
/// raw selectors (`@latest`, prefixes) are echoed because no Host key exists.
fn requested_session_id(command: &Command) -> String {
    let raw = match command {
        Command::Wait { session, .. } | Command::Tail { session, .. } => session.as_str(),
        _ => return String::new(),
    };
    let environment = std::env::var(session_target::SESSION_ENV).ok();
    session_target::resolve_input(raw, environment.as_deref()).unwrap_or_else(|_| raw.to_owned())
}

/// Convert a resolution deadline expiry for `wait`/`watch` into the timeout
/// outcome the resolved-Host path would have produced.
fn observation_timeout_outcome(
    command: &Command,
    error: &SessionResolveError,
    json_output: bool,
    deadline: Option<tokio::time::Instant>,
) -> Option<CliOutcome> {
    if !matches!(error, SessionResolveError::Core(CoreError::Timeout)) {
        return None;
    }
    if !matches!(command, Command::Wait { .. } | Command::Tail { .. }) {
        return None;
    }
    // Only an exhausted observation deadline becomes a timeout outcome; a
    // Host timeout that happened while budget remained stays an error.
    if remaining_budget(deadline).is_ok() {
        return None;
    }
    let session_id = requested_session_id(command);
    match command {
        Command::Wait { .. } => Some(wait_outcome(
            command,
            timed_out_observation(&session_id),
            false,
        )),
        Command::Tail { .. } => Some(tail_timeout_outcome(command, &session_id, json_output)),
        _ => None,
    }
}

struct Execution {
    host: Option<String>,
    json: bool,
    yes: bool,
    show_reasoning: bool,
}

impl Execution {
    /// Interactive prompts are allowed only when stdin is a terminal and
    /// structured `--json` output was not requested.
    fn is_interactive_with_tty(&self, stdin_is_terminal: bool) -> bool {
        !self.json && stdin_is_terminal
    }

    fn is_interactive(&self) -> bool {
        self.is_interactive_with_tty(std::io::stdin().is_terminal())
    }
}

/// Pairing state that survives a `host connect` interrupt: the resolved Host
/// (for pending-pairing and finish reporting) and whether pairing already
/// committed before the bounded readiness wait.
#[derive(Default)]
struct ConnectProgress {
    resolved_host: std::sync::Mutex<Option<String>>,
    committed: AtomicBool,
}

impl ConnectProgress {
    fn set_resolved(&self, host: &str) {
        *self
            .resolved_host
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(host.to_owned());
    }

    fn mark_committed(&self) {
        self.committed.store(true, Ordering::SeqCst);
    }

    /// Record that pairing committed and this is its resolved Host.
    fn resolve(&self, host: &str) {
        self.set_resolved(host);
        self.mark_committed();
    }

    fn resolved(&self) -> Option<String> {
        self.resolved_host
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn committed(&self) -> bool {
        self.committed.load(Ordering::SeqCst)
    }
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
    // keeps driving its fake Access and WebSocket sockets.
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
    // Completion describes the parser that already ran. It is answered before
    // any profile, configuration, secret store or Host access so it works in a
    // fresh shell with no sign-in, and before the message body is read.
    if let Command::Completion { shell } = &command {
        return completion_outcome(&command, *shell, json);
    }
    if matches!(command, Command::ListProfiles) {
        return match crate::profile::list_profiles(config.as_deref(), profile.as_deref()) {
            Ok(inventory) => {
                let human = crate::profile::render_profiles(&inventory);
                CliOutcome::success(&command, json!(inventory), human)
            }
            Err(error) => core_error_outcome(&command, error),
        };
    }
    // `app scenarios` renders the compiled-in catalog and needs no profile,
    // Core, secret store or network, so answer it before configuration
    // resolution like completion and profile listing.
    if matches!(
        command,
        Command::App {
            action: AppCommand::Scenarios,
            ..
        }
    ) {
        return crate::app::scenarios_outcome(&command);
    }
    if let Command::Send { operation_id, .. } = &mut command {
        operation_id.get_or_insert_with(Core::new_command_id);
    }
    // Pin once so app paths can race the interrupt before profile/Core work,
    // and the normal dispatch path can reuse the same signal future.
    let mut signal = std::pin::pin!(signal);
    // A scenario journey is deterministic and must not require a profile,
    // network or secret store.
    if let Command::App {
        scenario: Some(scenario),
        action,
    } = &command
    {
        let mut work = Box::pin(crate::app::run_scenario(
            scenario, action, &command, json, output,
        ));
        let outcome = tokio::select! {
            biased;
            _ = signal.as_mut() => {
                drop(work);
                CliOutcome::local_failure(
                    &command,
                    "cancelled",
                    "Interrupted; the app scenario was cancelled. Nothing was sent to the Host.".to_owned(),
                    2,
                )
            },
            result = &mut work => result,
        };
        return outcome;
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
    if let Command::App {
        scenario: None,
        action,
    } = &command
    {
        // Headless journeys that carry a `<SESSION_ID>` selector (`app open`
        // and `app select-model --session`) apply the same selector policy as
        // every other session command (`-` reads WHALEREIN_SESSION, `@latest`
        // selects the newest session, and a unique prefix expands against one
        // bounded recent page) before dispatch; forwarding the literal input
        // would target a session named `-`, `@latest`, or a truncated id.
        let mut action = action.clone();
        let mut resolved_host: Option<String> = cli.host.clone();
        if let Some(session) = action.session_id_mut() {
            let resolved = match resolution_or_interrupt(
                &mut signal,
                resolve_session_target(&core, &cli, session, None),
            )
            .await
            {
                Resolution::Completed(resolved) => resolved,
                Resolution::Interrupted => {
                    // Read-only resolution sent nothing; report pre-submission
                    // cancellation (exit 2) even for mutating actions such as
                    // `app select-model --session ...`.
                    return crate::signal::pre_submission_cancelled(&command);
                }
            };
            log_target_resolution(
                diagnostics,
                &core,
                "session",
                resolved.as_ref().err().map(SessionResolveError::code),
            );
            match resolved {
                Ok(key) => {
                    session.clone_from(&key.session_id);
                    resolved_host = Some(key.host_id);
                }
                Err(error) => return error.into_outcome(&command),
            }
        }
        let mut work = Box::pin(crate::app::run_live(
            &core,
            resolved_host.as_deref(),
            &action,
            &command,
            json,
            output,
        ));
        let outcome = tokio::select! {
            biased;
            _ = signal.as_mut() => {
                drop(work);
                app_interruption_outcome(&command, &action, core.diagnostic_id())
            },
            result = &mut work => result,
        };
        return outcome;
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
    if matches!(
        &command,
        Command::Sessions { .. } | Command::Models { .. } | Command::SessionCreate { .. }
    ) {
        let resolved = match resolution_or_interrupt(
            &mut signal,
            core.resolve_operation_host(cli.host.as_deref()),
        )
        .await
        {
            Resolution::Completed(resolved) => resolved,
            Resolution::Interrupted => return interrupted_before_dispatch(&command),
        };
        log_target_resolution(
            diagnostics,
            &core,
            "host",
            resolved.as_ref().err().map(CoreError::code),
        );
        match resolved {
            Ok(host) => match &mut command {
                Command::Sessions { host: selected, .. }
                | Command::Models { host: selected, .. }
                | Command::SessionCreate { host: selected, .. } => *selected = host,
                _ => {}
            },
            Err(error) => return core_error_outcome(&command, error),
        }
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
    // travels with the request; no ambient Host scope is installed. This is
    // also the one place that reads `WHALEREIN_SESSION` and expands a unique
    // short session prefix, so every session command shares the policy.
    let key = if let Some(session) = command.session_id() {
        let resolve = async {
            let resolve = resolve_session_target(&core, &cli, session, deadline);
            match deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, resolve).await {
                    Ok(resolved) => resolved,
                    Err(_) => Err(SessionResolveError::Core(CoreError::Timeout)),
                },
                None => resolve.await,
            }
        };
        let resolved = match resolution_or_interrupt(&mut signal, resolve).await {
            Resolution::Completed(resolved) => resolved,
            Resolution::Interrupted => return interrupted_before_dispatch(&command),
        };
        log_target_resolution(
            diagnostics,
            &core,
            "session",
            resolved.as_ref().err().map(SessionResolveError::code),
        );
        match resolved {
            Ok(key) => Some(key),
            Err(error) => {
                if let Some(outcome) = observation_timeout_outcome(&command, &error, json, deadline)
                {
                    return outcome;
                }
                return error.into_outcome(&command);
            }
        }
    } else {
        None
    };
    let key = key.as_ref();

    // `answer` owns a richer interrupt path: it asks the Host to cancel the
    // open answer and only then reports unknown. Racing that against the
    // generic handler would exit before the cancellation request is sent.
    let may_submit = command.semantics().may_submit;
    let before = if may_submit {
        pending_commands(&core)
    } else {
        Vec::new()
    };
    let cancellation = Cancellation::new();
    let connect_progress = ConnectProgress::default();
    let result = if matches!(command, Command::Answer { .. }) {
        run_answer(&core, &cli, &command, key, signal).await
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
            &connect_progress,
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
                    Err(_) => Ok(finish_core_result_for(
                        &core,
                        &command,
                        None,
                        key,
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
            &connect_progress,
            output,
            #[cfg(any(test, feature = "bench"))]
            &cli_bench,
        ));
        tokio::select! {
            biased;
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
                    let resolved = connect_progress.resolved();
                    if let Ok(Some((id, host))) =
                        pending_pairing(&core, &command, resolved.as_deref())
                    {
                        return uncertain_pairing(&core, &command, &id, &host);
                    }
                    if connect_progress.committed() {
                        if let Some(host) = resolved.as_deref() {
                            return paired_connection_interrupted(&core, &command, host);
                        }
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
            },
            result = &mut work => result,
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
    let resolved = connect_progress.resolved();
    let mut outcome = finish_core_result_for(&core, &command, resolved.as_deref(), key, result);
    if let Some(key) = key {
        outcome.set_session_target(&command, key);
    }
    outcome
}

/// Commands that can create a journaled command identity. Only these need the
/// pre-dispatch pending snapshot; read-only commands must not open the cache
/// just to answer an interrupt (opening it changes revocation retention
/// reporting).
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

fn pending_pairing(
    core: &Core,
    command: &Command,
    resolved_host: Option<&str>,
) -> Result<Option<(String, String)>, CoreError> {
    match core.client_config().service {
        ClientService::WhaleReinCloud => {
            let Command::Connect { host, .. } = command else {
                return Ok(None);
            };
            let Some(target) = resolved_host.or(host.as_deref()) else {
                return Ok(None);
            };
            Ok(core
                .pending_cloud_pairings()?
                .into_iter()
                .find(|(_, id)| id == target))
        }
        ClientService::Standalone => core.pending_standalone_pairing(),
    }
}

fn pending_commands(core: &Core) -> Vec<whalerein_core::api::PendingCommand> {
    core.pending_commands().unwrap_or_default()
}

/// Test-only wrapper for callers that have no resolved session target.
#[cfg(test)]
fn finish_core_result(
    core: &Core,
    command: &Command,
    resolved_host: Option<&str>,
    result: Result<CliOutcome, CoreError>,
) -> CliOutcome {
    finish_core_result_for(core, command, resolved_host, None, result)
}

fn finish_core_result_for(
    core: &Core,
    command: &Command,
    resolved_host: Option<&str>,
    target: Option<&SessionKey>,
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
                if let Ok(Some((id, host))) = pending_pairing(core, command, resolved_host) {
                    return uncertain_pairing(core, command, &id, &host);
                }
            }
            let mut outcome = core_error_outcome_for(command, error, target);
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

/// Human label for the selected default Host.
fn default_host_label(host: &str) -> String {
    format!("Default Host: {}", sanitize_field(host))
}

/// Human label for a completed Cloud Host revocation.
fn revoke_cloud_label(host: &str) -> String {
    format!("Device revocation for Host {}.", sanitize_field(host))
}

fn app_interruption_outcome(
    command: &Command,
    action: &AppCommand,
    diagnostic_id: &str,
) -> CliOutcome {
    // Read-only app actions can be cancelled without claiming work was
    // submitted; mutating actions share the unjournaled-effect uncertainty
    // contract.
    if !action.mutates() {
        return CliOutcome::local_failure(
            command,
            "cancelled",
            "Interrupted; the app command was cancelled. Nothing was sent to the Host.".to_owned(),
            2,
        );
    }
    let mut outcome = CliOutcome::local_failure_with_diagnostic(
        command,
        "unknown",
        "Interrupted after the app command started; it may already have submitted work. Inspect `whalerein operation list` and the session state before retrying. Do not resend.".to_owned(),
        7,
        diagnostic_id,
    );
    outcome.data = Some(json!({
        "interrupted": true,
        "effect": "unobservable",
        "retained_commands": [],
    }));
    outcome
}

/// A Cloud Host revocation is only complete when the server reports the
/// grant removed. A pending revocation still leaves the grant active until
/// the Host relay replays it, so it must not render as a successful revoke.
fn cloud_revocation_outcome(
    command: &Command,
    host: &str,
    result: whalerein_core::api::CloudRevocationOutcome,
    diagnostic_id: &str,
) -> CliOutcome {
    use whalerein_core::api::CloudRevocationState;
    match result.state {
        CloudRevocationState::Revoked => CliOutcome::success(
            command,
            json!({"host_id": host, "revocation": result}),
            revoke_cloud_label(host),
        ),
        CloudRevocationState::RevocationPending => {
            let mut outcome = CliOutcome::local_failure_with_diagnostic(
                command,
                "revocations_pending",
                format!(
                    "Device revocation for Host {} is pending; the Host grant may still be active. Retry `whalerein device revoke --host {} --yes` after the Host relay recovers.",
                    sanitize_field(host),
                    crate::output::shell_quote(host),
                ),
                8,
                diagnostic_id,
            );
            outcome.data = Some(json!({
                "host_id": host,
                "revocation": result,
                "revoked": false,
            }));
            outcome
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    core: &Core,
    cli: &Execution,
    command: &Command,
    key: Option<&SessionKey>,
    deadline: Option<tokio::time::Instant>,
    cancellation: &Cancellation,
    connect_progress: &ConnectProgress,
    output: &mut (impl std::io::Write + Send),
    #[cfg(any(test, feature = "bench"))] cli_bench: &BenchContext,
) -> Result<CliOutcome, CoreError> {
    let result = match command {
        // App journeys drive `AppController` and are routed before this
        // dispatcher; this arm only keeps the match exhaustive.
        Command::App { .. } => {
            return Ok(CliOutcome::local_failure(
                command,
                "internal_error",
                "app command was routed to the raw dispatcher",
                1,
            ))
        }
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
                default_host_label(host),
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
                connect_progress,
            )
            .await
        }
        Command::Connect { host, .. } => {
            if core.client_config().service == ClientService::WhaleReinCloud {
                let selected = resolve_cloud_connect_host(core, host.as_deref()).await?;
                connect_progress.set_resolved(&selected);
                let outcome = core.connect_cloud(&selected).await?;
                connect_progress.mark_committed();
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
            active,
            attention,
            cwd,
            limit,
        } => {
            // Core owns the listing policy: Agent resolution, page bounds,
            // multi-page assembly and stale-cursor recovery. The CLI forwards
            // the filters and applies its documented display policy below.
            let mut list = core
                .list_all_sessions(&SessionInventoryRequest {
                    host_id: host.clone(),
                    agent: instance.clone(),
                    query: search.clone().unwrap_or_default(),
                    include_archived: *all,
                    page_limit: None,
                })
                .await?;
            retain_visible_sessions(&mut list, *all);
            if let Some(search) = search {
                // Defensive echo of the Host-side rule for a Host that ignored
                // `query`: Core owns it (`matches_session_query`), so the
                // working directory and multi-term AND semantics stay identical
                // instead of shrinking matches to one title substring.
                list.sessions.retain(|session| {
                    whalerein_core::api::matches_session_query(&session.title, &session.cwd, search)
                });
            }
            filter_sessions_by_state(&mut list, *active, *attention);
            // The working-directory filter runs before the display cap so a
            // `--limit` counts matching sessions instead of truncating first.
            session_target::filter_sessions_by_cwd(&mut list, cwd.as_deref());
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
                            sanitize_field(&receipt.session_id),
                            sanitize_field(
                                receipt
                                    .warning_code
                                    .as_deref()
                                    .unwrap_or("workspace attach incomplete")
                            )
                        ),
                        Some(receipt) if receipt.disposition == "READY" => {
                            format!("Session {} is ready.\n", sanitize_field(&receipt.session_id))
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
            // A fresh profile has no state directory yet; operation list must
            // not initialize one just to look for retained revocation evidence.
            let retained_unconfirmed = if core.data_dir().is_dir() {
                core.unconfirmed_revoked_commands()?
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
                    sanitize_field(&send.operation_id),
                    sanitize_field(&send.target.host_id),
                    sanitize_field(&send.target.session_id)
                ));
            }
            for entry in &commands {
                if sends
                    .iter()
                    .all(|send| send.operation_id != entry.request_id)
                {
                    human.push_str(&format!(
                        "{}  {}  {}\n",
                        sanitize_field(&entry.request_id),
                        sanitize_field(&entry.host_id),
                        entry.status.as_str()
                    ));
                }
            }
            for request in &retained_unconfirmed {
                // Revocation retains only opaque request identities; the Host
                // and command identity were deliberately not kept in that file.
                human.push_str(&format!(
                    "{}  unconfirmed_revoked\n",
                    sanitize_field(request)
                ));
            }
            for (id, host) in &pairings {
                human.push_str(&format!(
                    "{}  {}  pairing\n",
                    sanitize_field(id),
                    sanitize_field(host)
                ));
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
                json!({"sends": sends, "pending_commands": commands, "unconfirmed_revoked_commands": retained_unconfirmed, "pending_pairing": pairings.first(), "pending_pairings": pairings, "pairing_history": pairing_history}),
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
                    // Recovery can surface a lifecycle receipt whose terminal
                    // disposition is UNKNOWN or FAILED (for example a fork
                    // whose native outcome is uncertain). Project it through
                    // the same lifecycle contract as `session fork`/`create`
                    // so an uncertain or failed operation never looks like
                    // exit-0 success. READY/READY_WITH_WARNING stay success
                    // and keep the historical receipt rendering.
                    if handle.lifecycle_receipt.is_some() && lifecycle_exit_code(&handle) != 0 {
                        let human = render_lifecycle_outcome(&handle)
                            .unwrap_or_else(|| render_command(&handle));
                        Ok(CliOutcome::lifecycle(
                            command,
                            &handle,
                            lifecycle_error_code(&handle),
                            human,
                            lifecycle_exit_code(&handle),
                        ))
                    } else {
                        Ok(CliOutcome::success(
                            command,
                            command_data(&handle),
                            render_command(&handle),
                        ))
                    }
                }
                Err(CoreError::UnknownResult | CoreError::Timeout | CoreError::Unavailable(_)) => {
                    Ok(uncertain_send(core, command, request, None))
                }
                Err(error) => Err(error),
            }
        }
        Command::Tail {
            once, until_idle, ..
        } => {
            let key = resolved_key(key)?;
            // Resolution already ran inside the same budget, so tail gets only
            // what is left of the original deadline.
            let timeout = match remaining_budget(deadline) {
                Ok(timeout) => timeout,
                // Discovery consumed the whole window: keep watch's clean
                // timeout stop instead of turning it into a hard error.
                Err(_) => return Ok(tail_timeout_outcome(command, &key.session_id, cli.json)),
            };
            tail(
                core,
                command,
                cli,
                key,
                *once,
                *until_idle,
                timeout,
                output,
                #[cfg(any(test, feature = "bench"))]
                cli_bench,
            )
            .await
        }
        Command::Wait { .. } => {
            let key = resolved_key(key)?;
            let remaining = match remaining_budget(deadline) {
                Ok(remaining) => remaining,
                Err(_) => Some(Duration::ZERO),
            };
            let timeout_ms = remaining
                .map(|remaining| remaining.as_millis() as u64)
                .unwrap_or(DEFAULT_WAIT_TIMEOUT.as_millis() as u64);
            if timeout_ms == 0 {
                // No slice time left after resolution: a timeout observation
                // still honours `--fail-on-timeout` like a Host-side timeout.
                return Ok(wait_outcome(
                    command,
                    timed_out_observation(&key.session_id),
                    false,
                ));
            }
            let observation = core.wait_session(key, timeout_ms).await?;
            Ok(wait_outcome(command, observation, true))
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
            let input =
                match read_message_input(text, *stdin, file.as_deref())? {
                    Some(input) => input,
                    None => return Ok(CliOutcome::local_failure(
                        command,
                        "cancelled",
                        "Interrupted while reading standard input; nothing was sent to the Host.",
                        2,
                    )),
                };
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
                Some(_) => {
                    // The positional is a selector (`-`, `@latest`, a unique
                    // prefix): every session command forwards the resolved id,
                    // never the raw argument.
                    let key = resolved_key(key)?;
                    (key.host_id.clone(), key.session_id.clone())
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
        Command::Answer { .. } => {
            unreachable!("Command::Answer is handled directly by run_answer")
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
            if explicit_guard.is_none() && !cli.is_interactive() {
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
                let text = match read_message_input(
                    text.as_deref().unwrap_or_default(),
                    *stdin,
                    file.as_deref(),
                )? {
                    Some(text) => text,
                    None => return Ok(CliOutcome::local_failure(
                        command,
                        "cancelled",
                        "Interrupted while reading standard input; nothing was sent to the Host.",
                        2,
                    )),
                };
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
            Ok(cloud_revocation_outcome(
                command,
                &host,
                result,
                core.diagnostic_id(),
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
        // Completion and `profile list` are answered before dispatch, before
        // any Core or Host access; this arm only keeps the match exhaustive.
        Command::Completion { .. } | Command::ListProfiles => Ok(CliOutcome::local_failure(
            command,
            "internal_error",
            "local command was routed to the raw dispatcher",
            1,
        )),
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

/// A signal during the bounded post-pairing Host readiness wait must not claim
/// that the connection was cancelled: pairing already committed and persisted.
/// Report the confirmed pairing with an interrupted/unconfirmed connection so
/// the caller retries the connection wait instead of pairing again.
fn paired_connection_interrupted(core: &Core, command: &Command, host: &str) -> CliOutcome {
    let mut outcome = core_error_outcome(command, CoreError::Timeout);
    if let Some(error) = outcome.error.as_mut() {
        error.diagnostic_id = Some(core.diagnostic_id().to_owned());
        error.message = format!(
            "Host {} is paired, but the connection wait was interrupted. Retry `whalerein host connect {}`.",
            sanitize_field(host),
            sanitize_field(host),
        );
    }
    let _ = core.save_failure("timeout");
    outcome.data = Some(json!({
        "host_id": host,
        "paired": true,
        "ws_ready": false,
        "interrupted": true,
    }));
    outcome
}

fn read_message_input(
    text: &str,
    stdin: bool,
    file: Option<&std::path::Path>,
) -> Result<Option<String>, CoreError> {
    const MAX_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;
    let bytes = if stdin {
        match read_stdin_bounded(MAX_MESSAGE_BYTES) {
            Ok(bytes) => bytes,
            Err(StdinReadError::Interrupted) => return Ok(None),
            Err(StdinReadError::TooLarge) => {
                return Err(CoreError::InvalidInput(
                    "Message input exceeds 16 MiB.".into(),
                ))
            }
            Err(StdinReadError::Io) => {
                return Err(CoreError::InvalidInput(
                    "Could not read a UTF-8 message.".into(),
                ))
            }
        }
    } else if let Some(path) = file {
        let file = std::fs::File::open(path)
            .map_err(|_| CoreError::InvalidInput("Could not open the message file.".into()))?;
        let mut bytes = Vec::new();
        file.take(MAX_MESSAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CoreError::InvalidInput("Could not read a UTF-8 message.".into()))?;
        if bytes.len() as u64 > MAX_MESSAGE_BYTES {
            return Err(CoreError::InvalidInput(
                "Message input exceeds 16 MiB.".into(),
            ));
        }
        bytes
    } else {
        return Ok(Some(text.to_owned()));
    };
    let message = String::from_utf8(bytes)
        .map_err(|_| CoreError::InvalidInput("Could not read a UTF-8 message.".into()))?;
    Ok(Some(message))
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

async fn run_answer<S>(
    core: &Core,
    cli: &Execution,
    command: &Command,
    key: Option<&SessionKey>,
    mut signal: std::pin::Pin<&mut S>,
) -> Result<CliOutcome, CoreError>
where
    S: std::future::Future<Output = ()>,
{
    let Command::Answer {
        batch,
        epoch,
        version,
        digest,
        phase,
        input,
        command_id,
        ..
    } = command
    else {
        unreachable!("run_answer called for non-Answer command");
    };
    let expected = match (epoch.as_ref(), version, digest.as_deref(), phase.as_deref()) {
        (Some(epoch), Some(version), Some(digest), Some(phase)) => {
            validate_requested_question_phase(phase)?;
            let digest =
                parse_digest(digest).map_err(|error| CoreError::InvalidInput(error.message))?;
            Some((epoch, *version, digest, phase))
        }
        _ => None,
    };
    let key = resolved_key(key)?;
    if let Some(command_id) = command_id {
        // An explicit command id is a recovery handle first. Recover the
        // durable Host journal outcome without reading or re-validating the
        // question batch, which may already have settled or advanced. Only a
        // proven absent command falls through to a fresh answer.
        let recovered = tokio::select! {
            biased;
            _ = &mut signal => {
                return Ok(CliOutcome::local_failure(
                    command,
                    "cancelled",
                    "Question answer cancelled before submission.",
                    2,
                ));
            }
            result = core.recover_answer_command(key, command_id) => result?,
        };
        if let Some(handle) = recovered {
            if handle.status != OnlineStatus::Succeeded {
                return Err(CoreError::UnknownResult);
            }
            let Some(receipt) = &handle.question_receipt else {
                // Defensive parity with Core's refusal: a recovered durable
                // command that is not a question answer is a conflict with the
                // requested answer operation, never its success or an ambiguous
                // answer outcome.
                return Err(CoreError::Conflict(
                    "recovered command is not a question answer".into(),
                ));
            };
            if receipt.batch_id != batch.as_str() {
                return Err(CoreError::Conflict(
                    "Recovered answer belongs to another question batch.".into(),
                ));
            }
            return Ok(CliOutcome::success(
                command,
                command_data(&handle),
                render_command(&handle),
            ));
        }
    }
    if input.is_none() && !cli.is_interactive() {
        return Err(CoreError::InvalidInput(
            "Run in a terminal to answer interactively, or supply --input FILE.".into(),
        ));
    }
    let read_result = tokio::select! {
        biased;
        _ = &mut signal => {
            return Ok(CliOutcome::local_failure(
                command,
                "cancelled",
                "Question answer cancelled before submission.",
                2,
            ));
        }
        result = core.read_question(key, batch) => result,
    };
    let current = match read_result {
        Ok(current) => current,
        Err(error) if error.code() == "not_found" => {
            return Err(CoreError::Conflict(
                "question unavailable; refresh before answering".into(),
            ));
        }
        Err(error) => return Err(error),
    };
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
    if current.content_unavailable {
        return Err(CoreError::payload_too_large(
            "Question detail exceeds the transport budget.",
        ));
    }
    if !current.answerable {
        return Err(CoreError::Conflict(
            "Question content is unavailable or cannot be answered. Refresh the question list."
                .into(),
        ));
    }
    let answers = if let Some(path) = input {
        let answers = match read_question_answers_interruptible(path, signal.as_mut()).await {
            Ok(answers) => answers,
            // A signal observed while the answer input was still being read is
            // a local cancellation: nothing has been submitted to the Host.
            Err(AnswerReadFailure::Interrupted) => {
                return Ok(CliOutcome::local_failure(
                    command,
                    "cancelled",
                    "Question answer cancelled before submission.",
                    2,
                ));
            }
            Err(AnswerReadFailure::Invalid(error)) => {
                return Err(CoreError::InvalidInput(error.message));
            }
        };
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
    // A signal that arrived after the input read/confirmation finished but
    // before dispatch must still be treated as pre-submission cancellation.
    if signal_pending(signal.as_mut()).await {
        return Ok(CliOutcome::local_failure(
            command,
            "cancelled",
            "Question answer cancelled before submission.",
            2,
        ));
    }
    let actual_id = command_id.clone().unwrap_or_else(Core::new_command_id);
    let answer = core.answer_question_with_id(key, &current, answers, Some(&actual_id));
    let (outcome, interrupted) = if current.phase == "QUESTION_OPEN" {
        match wait_open_answer(
            answer,
            signal,
            || core.cancel_question_answer(key, &actual_id),
            Duration::from_millis(whalerein_core::api::CONTROL_REQUEST_TTL_MS),
            Duration::from_millis(250),
        )
        .await
        {
            OpenAnswerWait::Finished(result, interrupted) => (*result, interrupted),
            OpenAnswerWait::CancellationRequested => {
                return Ok(unknown_outcome(
                    core,
                    command,
                    format!(
                        "Cancellation requested for command {actual_id}; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`."
                    ),
                ));
            }
            OpenAnswerWait::CancellationUnconfirmed => {
                return Ok(unknown_outcome(
                    core,
                    command,
                    format!(
                        "Cancellation was not confirmed for command {actual_id}; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`."
                    ),
                ));
            }
        }
    } else {
        tokio::select! {
            result = answer => (result, false),
            _ = &mut signal => {
                return Ok(unknown_outcome(
                    core,
                    command,
                    format!(
                        "Outcome of command {actual_id} is unconfirmed; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`."
                    ),
                ));
            }
        }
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
            Ok(unknown_outcome(
                core,
                command,
                format!(
                    "Outcome of command {actual_id} is unconfirmed; recover its result with `whalerein operation list` and `whalerein operation recover <request-id>`."
                ),
            ))
        }
        Err(error) => Err(error),
    }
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
    lines.push(format!("Host ID: {}", sanitize_field(&prompt.host_id)));
    lines.push(format!("Access: {}", sanitize_field(&prompt.access_url)));
    lines.push(format!(
        "Fingerprint: {}",
        sanitize_field(&prompt.fingerprint_display)
    ));
    lines
}

async fn pair(
    core: &Core,
    command: &Command,
    cli: &Execution,
    uri: &str,
    fingerprint: Option<&str>,
    name: Option<&str>,
    connect_progress: &ConnectProgress,
) -> Result<CliOutcome, CoreError> {
    // `-` reads the invitation from standard input so the one-time token never
    // appears in argv, `ps` output or shell history. Surrounding whitespace is
    // removed; the Core parser validates and bounds the value.
    let uri_owned;
    let uri = if uri == "-" {
        let bytes = match read_stdin_bounded(16_384) {
            Ok(bytes) => bytes,
            Err(StdinReadError::Interrupted) => return Ok(CliOutcome::local_failure(
                command,
                "cancelled",
                "Interrupted while reading the pairing invitation; nothing was sent to the Host.",
                2,
            )),
            Err(StdinReadError::TooLarge) => {
                return Err(CoreError::InvalidInput(
                    "invitation exceeds the input limit".into(),
                ))
            }
            Err(StdinReadError::Io) => {
                return Err(CoreError::InvalidInput(
                    "pairing URI could not be read from standard input".into(),
                ))
            }
        };
        let text = String::from_utf8(bytes).map_err(|_| {
            CoreError::InvalidInput("pairing URI could not be read from standard input".into())
        })?;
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
    let interactive = cli.is_interactive();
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
            connect_progress.resolve(&outcome.host_id);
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
            data["ws_ready"] = json!(true);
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
            data["ws_ready"] = json!(false);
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

/// Tracks Core's normalized run-state and question facets for `session watch --until-idle`.
///
/// The decision uses the same vocabulary as `session wait`: pending user input
/// wins over an idle phase, a question batch stops only when it is answerable,
/// and an idle phase stops only once the approval query (`approvals_loaded`) is
/// ready and the question facet is authoritative: `Current`, or `Unsupported`
/// for a Host without question capability. `Loading`, `Stale`, and
/// `Unavailable` never establish idle, and a `Reset` clears both readiness
/// flags so a reconnect must re-establish them.
#[derive(Default)]
struct UntilIdleGate {
    idle_ready: bool,
    questions_settled: bool,
}

impl UntilIdleGate {
    fn observe(&mut self, payload: &SessionEventPayload) -> Option<&'static str> {
        match payload {
            SessionEventPayload::Conversation(ViewUpdate::State(state)) => {
                if state
                    .approvals
                    .iter()
                    .any(|approval| approval.state == ApprovalState::Pending)
                {
                    self.idle_ready = false;
                    return Some("awaiting_approval");
                }
                self.idle_ready = state.run_phase == RunPhase::Idle && state.approvals_loaded;
                (self.idle_ready && self.questions_settled).then_some("idle")
            }
            SessionEventPayload::Conversation(ViewUpdate::Reset) => {
                self.idle_ready = false;
                self.questions_settled = false;
                None
            }
            SessionEventPayload::Questions(view) => {
                if view.batches.iter().any(|batch| batch.answerable) {
                    return Some("awaiting_question");
                }
                self.questions_settled = matches!(
                    view.freshness,
                    QuestionFreshness::Current | QuestionFreshness::Unsupported
                );
                (self.idle_ready && self.questions_settled).then_some("idle")
            }
            _ => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn tail(
    core: &Core,
    command: &Command,
    cli: &Execution,
    key: &SessionKey,
    once: bool,
    until_idle: bool,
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
    let mut stop_reason: Option<&'static str> = None;
    let mut idle_gate = UntilIdleGate::default();
    let mut write_error: Option<std::io::Error> = None;
    let mut attached = false;
    let mut emitted = 0u64;
    // Keep the live stream independent of a full history replay. `--until-idle`
    // also subscribes to the question facet, because an answerable question is a
    // stop condition alongside Core's normalized run state; the default watch
    // subscription stays conversation-only.
    let interests = if until_idle {
        ObservationInterests::both().with_recent_history(100, 256 * 1024)
    } else {
        ObservationInterests::conversation().with_recent_history(100, 256 * 1024)
    };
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
            let stop_after = until_idle
                .then(|| idle_gate.observe(&event.payload))
                .flatten();
            let SessionEventPayload::Conversation(update) = event.payload else {
                if let Some(reason) = stop_after {
                    stopped = true;
                    stop_reason = Some(reason);
                    observation.close().await;
                    break;
                }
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
            if !text.is_empty() {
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
                    Err(crate::stream::WriteFailure::Closed) => {
                        // The consumer closed the pipe (`tail | head -1`): stop the
                        // stream cleanly instead of panicking on the next write.
                        closed = true;
                        stopped = true;
                        observation.close().await;
                        break;
                    }
                    Err(crate::stream::WriteFailure::Failed(error)) => {
                        write_error = Some(error);
                        stopped = true;
                        observation.close().await;
                        break;
                    }
                }
            }
            // The event that proves the stop condition is still rendered above,
            // so the human stream ends with the state or question it matched.
            if let Some(reason) = stop_after {
                stopped = true;
                stop_reason = Some(reason);
                observation.close().await;
                break;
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
    if let Some(error) = write_error {
        return Err(CoreError::Internal(format!("output write failed: {error}")));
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
    if until_idle && !finished && stop_reason.is_none() {
        // `--timeout` fired before Core reported a stop condition; the
        // observation itself is still a clean streaming stop. A stop condition
        // already proven before the deadline is not overwritten by the race.
        stop_reason = Some("timeout");
    }
    if let Some(reason) = stop_reason {
        if !json_output {
            let _ = crate::stream::to_stderr(
                format!("Session {}: {reason}\n", sanitize_field(session)).as_bytes(),
            );
        }
    }
    let mut data = json!({ "session_id": session, "events": emitted });
    if let Some(reason) = stop_reason {
        data["stop_reason"] = json!(reason);
    }
    Ok(CliOutcome::success(command, data, String::new()))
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
                cli.is_interactive(),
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
    match destructive_decision(cli.yes, cli.is_interactive()) {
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

    eprint!("{prompt} ");
    let _ = std::io::stderr().flush();

    // A blocking line read cannot observe the async signal handler, and a
    // partial line must stay interruptible. Poll and read one byte at a time
    // through the shared sync handler; Ctrl-C is a refusal (the safe default),
    // and bytes after the newline remain queued for the next prompt.
    let mut guard = crate::signal::sync_interrupt::Guard::install();
    let answer = crate::signal::read_fd_line_interruptible(
        libc::STDIN_FILENO,
        crate::signal::MAX_PROMPT_LINE_BYTES,
        || guard.take_interrupted(),
    );
    if guard.restore_and_take_interrupt() {
        None
    } else {
        answer
    }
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

fn decode_question_answers(
    text: &str,
) -> Result<Vec<whalerein_core::api::QuestionAnswer>, CliError> {
    #[derive(serde::Deserialize)]
    struct Input {
        answers: Vec<whalerein_core::api::QuestionAnswer>,
    }
    if text.len() > 1024 * 1024 {
        return Err(CliError::new(
            "invalid_argument",
            "answer input exceeds 1 MiB",
        ));
    }
    serde_json::from_str::<Input>(text)
        .map(|input| input.answers)
        .map_err(|_| CliError::new("invalid_argument", "invalid structured answer input"))
}

fn read_question_answers(
    path: &std::path::Path,
) -> Result<Vec<whalerein_core::api::QuestionAnswer>, CliError> {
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
    decode_question_answers(&text)
}

enum AnswerReadFailure {
    Interrupted,
    Invalid(CliError),
}

/// Structured answer input that can be interrupted while it is being read.
///
/// `--input -` is read through the bounded interruptible stdin helper so a
/// signal cancels before submission instead of waiting for EOF. Regular files
/// keep the existing bounded synchronous read; non-regular inputs (FIFOs or
/// devices) also retain the historical blocking open/read.
async fn read_question_answers_interruptible<S>(
    path: &std::path::Path,
    signal: std::pin::Pin<&mut S>,
) -> Result<Vec<whalerein_core::api::QuestionAnswer>, AnswerReadFailure>
where
    S: std::future::Future<Output = ()>,
{
    if path != std::path::Path::new("-") {
        return read_question_answers(path).map_err(AnswerReadFailure::Invalid);
    }
    let bytes = match read_stdin_bounded_interruptible(1024 * 1024, signal).await {
        Ok(bytes) => bytes,
        Err(StdinReadError::Interrupted) => return Err(AnswerReadFailure::Interrupted),
        Err(StdinReadError::TooLarge) => {
            return Err(AnswerReadFailure::Invalid(CliError::new(
                "invalid_argument",
                "answer input exceeds 1 MiB",
            )))
        }
        Err(StdinReadError::Io) => {
            return Err(AnswerReadFailure::Invalid(CliError::new(
                "invalid_argument",
                "could not read answer input",
            )))
        }
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        AnswerReadFailure::Invalid(CliError::new(
            "invalid_argument",
            "could not read answer input",
        ))
    })?;
    decode_question_answers(text).map_err(AnswerReadFailure::Invalid)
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

#[cfg(test)]
mod session_target_cli_tests;

#[cfg(test)]
mod label_tests;

#[cfg(test)]
mod recovery_and_timeout_tests;
