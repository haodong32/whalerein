//! Command-line arguments. The CLI only parses user input; all protocol work
//! lives in `whalerein-core`.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Delivery {
    StartIfIdle,
    EnqueueAfterRun,
    Steer,
}

impl From<Delivery> for whalerein_core::api::DeliveryMode {
    fn from(value: Delivery) -> Self {
        match value {
            Delivery::StartIfIdle => Self::StartIfIdle,
            Delivery::EnqueueAfterRun => Self::EnqueueAfterRun,
            Delivery::Steer => Self::Steer,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LoginEnvironment {
    Production,
    Staging,
    Local,
}

impl From<LoginEnvironment> for whalerein_core::api::Environment {
    fn from(value: LoginEnvironment) -> Self {
        match value {
            LoginEnvironment::Production => Self::Production,
            LoginEnvironment::Staging => Self::Staging,
            LoginEnvironment::Local => Self::Local,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "whalerein",
    version,
    about = "WhaleRein remote-control client",
    after_help = "Start with `whalerein login` (production) or `whalerein login --environment local`.\nThen run: host list → host connect HOST → session list → session send SESSION TEXT.\nStandalone: select a Standalone configuration and run host connect --invite-stdin."
)]
pub struct Cli {
    /// Emit the stable `{schema:"whalerein/client/v1", command, data|error}` object.
    #[arg(long, global = true)]
    pub json: bool,

    /// Show detailed, redacted diagnostics on stderr.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Render model reasoning blocks in live, history and send output.
    /// Reasoning is hidden by default; this flag never changes authorization.
    #[arg(long, global = true)]
    pub show_reasoning: bool,

    /// Show complete tool result text in human output.
    /// The default truncates long tool results; JSON stays complete.
    #[arg(long, global = true)]
    pub full: bool,

    /// Consent to confirmation prompts (pairing, revoke, forget, diagnostic overwrite).
    #[arg(long, global = true)]
    pub yes: bool,

    /// Select a named profile. Otherwise use the last profile selected by login.
    #[arg(long, global = true, value_name = "NAME", conflicts_with = "config")]
    pub profile: Option<String>,

    /// Select the client TOML file (default ~/.whalerein/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Store credentials in a private local directory. Defaults to the OS keyring.
    #[cfg(unix)]
    #[arg(long, global = true, value_name = "PATH")]
    pub secrets_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: AccountArgs,
}

#[derive(Debug, Subcommand)]
enum AccountArgs {
    /// Sign in to the selected WhaleRein Cloud environment in a browser.
    Login {
        /// Cloud environment for a new profile. Defaults to production.
        #[arg(long, value_enum)]
        environment: Option<LoginEnvironment>,
    },
    /// Switch the default named client profile.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Clear this instance's Cloud sign-in.
    Logout,
    /// Print a shell completion script for this command grammar.
    Completion {
        /// Shell whose completion script is written to stdout.
        #[arg(value_enum, value_name = "SHELL")]
        shell: clap_complete::Shell,
    },
    /// Inspect configuration, sign-in and Device access.
    Status,
    /// Show the Host runtime snapshot and local unfinished command counts.
    Doctor {
        /// Select the Host whose canonical runtime snapshot is rendered.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        /// Remove the last failure's local diagnostic metadata.
        #[arg(long, conflicts_with = "export")]
        clear_diagnostics: bool,
        /// Write the captured redacted diagnostic report. A new file is created
        /// without a second prompt; an existing regular file needs --yes or an
        /// interactive overwrite confirmation.
        #[arg(long, value_name = "FILE")]
        export: Option<PathBuf>,
    },
    /// Inspect or revoke Cloud app sign-ins.
    Account {
        #[command(subcommand)]
        action: CloudAccountArgs,
    },
    /// Find, connect to, and inspect Hosts.
    Host {
        #[command(subcommand)]
        action: HostArgs,
    },
    /// Find the Agents shared by a Host.
    Agent {
        #[command(subcommand)]
        action: AgentArgs,
    },
    /// Find, create, and work with conversations.
    Session {
        #[command(subcommand)]
        action: SessionArgs,
    },
    /// Manage this client installation and its Host access.
    Device {
        #[command(subcommand)]
        action: DeviceArgs,
    },
    /// Inspect or recover a previously submitted operation.
    Operation {
        #[command(subcommand)]
        action: OperationArgs,
    },
    /// Drive the shared mobile state machine as a headless client.
    App {
        /// Deterministic scenario id. Omit to drive this profile's real Core.
        #[arg(long, value_name = "ID", global = true)]
        scenario: Option<String>,
        #[command(subcommand)]
        action: AppArgs,
    },
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// List managed client profiles and show the active selection.
    List,
    /// Use an existing profile for subsequent commands.
    Use { name: String },
}

impl AccountArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::Login { environment } => (Command::Login { environment }, None),
            Self::Profile {
                action: ProfileAction::List,
            } => (Command::ListProfiles, None),
            Self::Profile {
                action: ProfileAction::Use { name },
            } => (Command::UseProfile { name }, None),
            Self::Logout => (Command::Logout, None),
            Self::Completion { shell } => (Command::Completion { shell }, None),
            Self::Status => (Command::AccountStatus, None),
            Self::Doctor {
                host,
                clear_diagnostics,
                export,
            } => (
                Command::Doctor {
                    clear_diagnostics,
                    export,
                },
                host,
            ),
            Self::Account { action } => (
                match action {
                    CloudAccountArgs::Sessions => Command::AccountSessions,
                    CloudAccountArgs::RevokeAllSessions => Command::AccountRevokeAllSessions,
                    CloudAccountArgs::RevokeSession { id } => Command::AccountRevokeSession { id },
                },
                None,
            ),
            Self::Host { action } => action.into_command(),
            Self::Agent { action } => match action {
                AgentArgs::List { host } => (Command::AgentList, host),
                AgentArgs::Show { agent, host } => (Command::AgentShow { agent }, host),
            },
            Self::Session { action } => action.into_command(),
            Self::Device { action } => action.into_command(),
            Self::Operation { action } => action.into_command(),
            Self::App { scenario, action } => {
                let (action, host) = action.into_command();
                (Command::App { scenario, action }, host)
            }
        }
    }
}

#[derive(Debug, Subcommand)]
enum CloudAccountArgs {
    /// List Cloud sign-ins for your account.
    Sessions,
    /// Sign out every Cloud session for this account in the selected environment.
    RevokeAllSessions,
    /// Sign out a Cloud session belonging to your account.
    RevokeSession {
        #[arg(value_name = "SESSION_ID")]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum HostArgs {
    /// List Hosts for the selected Cloud or Standalone profile.
    List,
    /// Connect a Host or read a Standalone invitation from stdin.
    Connect {
        /// Host ID or unique name. Defaults to the sole connectable Cloud Host.
        #[arg(conflicts_with = "invite_stdin", value_name = "HOST")]
        host: Option<String>,
        #[arg(long)]
        invite_stdin: bool,
        #[arg(long, requires = "invite_stdin", value_name = "HEX")]
        fingerprint: Option<String>,
        #[arg(long, requires = "invite_stdin")]
        name: Option<String>,
    },
    /// Select a connected Host as the default.
    Default { host: String },
    /// Probe one Host and report its authoritative device connection.
    Status {
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Show one Host's live Agent catalog and connected-client count.
    Show {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AgentArgs {
    /// List Agents shared by one Host.
    List {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Show one Agent by its stable id or exact name.
    Show {
        #[arg(value_name = "AGENT")]
        agent: String,
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
}

impl HostArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::List => (Command::Hosts, None),
            Self::Show { host } => (Command::HostShow, host),
            Self::Connect {
                host,
                invite_stdin,
                fingerprint,
                name,
            } => (
                Command::Connect {
                    host,
                    invite_stdin,
                    fingerprint,
                    name,
                },
                None,
            ),
            Self::Default { host } => (Command::DefaultHost { host }, None),
            Self::Status { host } => (Command::HostStatus { host }, None),
        }
    }
}

#[derive(Debug, Subcommand)]
enum SessionArgs {
    /// List sessions on one host.
    List {
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        /// Filter to one shared Agent.
        #[arg(long = "agent", value_name = "AGENT")]
        instance: Option<String>,
        /// Include archived sessions and remove the default display limit.
        #[arg(long)]
        all: bool,
        /// Match case-insensitive terms against the title or working directory.
        #[arg(long, value_name = "QUERY")]
        search: Option<String>,
        /// Show only running sessions or sessions waiting for confirmation.
        #[arg(long, conflicts_with = "attention")]
        active: bool,
        /// Show only sessions waiting for approval or a question answer.
        #[arg(long)]
        attention: bool,
        /// Filter to one exact working directory (a trailing slash or backslash is ignored).
        #[arg(long, value_name = "PATH")]
        cwd: Option<String>,
        /// Maximum number of matching sessions to show.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        limit: Option<u32>,
    },
    /// Create or reuse a session on the selected Agent.
    Create {
        #[arg(long, conflicts_with = "workspace")]
        cwd: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        preset: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
        /// Create on one shared Agent. Required when several Agents are eligible.
        #[arg(long = "agent", value_name = "AGENT")]
        instance: Option<String>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Show a session's title, Agent, and current status.
    Show {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Read one bounded page of committed history, newest page first.
    History {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        /// Read the eligible encrypted local cache instead of the Source.
        #[arg(long)]
        cache: bool,
        /// Continue toward older history with a token from a previous page.
        /// Combine with --cache to continue a cache-sourced page.
        #[arg(long, value_name = "TOKEN", conflicts_with = "message")]
        continuation: Option<String>,
        /// Resolve one exact committed-message reference shown by send or history.
        #[arg(
            long,
            value_name = "REFERENCE",
            conflicts_with_all = ["continuation", "cache", "max_messages", "max_bytes"]
        )]
        message: Option<String>,
        /// Bound the number of messages in this page (1-1000).
        #[arg(long, value_name = "N")]
        max_messages: Option<u32>,
        /// Bound the encoded content bytes in this page.
        #[arg(long, value_name = "BYTES")]
        max_bytes: Option<u32>,
    },
    /// Download one verified attachment reference shown by `session history`.
    Download {
        /// Opaque attachment reference shown by `session history`.
        #[arg(index = 2, value_name = "REFERENCE")]
        reference: String,
        /// Destination directory for the verified file.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Explicitly replace an existing destination file.
        #[arg(long)]
        force: bool,
        /// Override the Source-suggested display name.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Overall download deadline in seconds (positive, decimals allowed).
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<String>,
        /// Select the Host that owns the attachment.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        /// Session identity that owns the attachment.
        #[arg(index = 1, value_name = "SESSION_ID")]
        session: String,
    },
    /// Fork the latest completed turn; the child shares the working directory.
    Fork {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Send a user message to a session.
    Send {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Delivery mode. start-if-idle checks a sampled state and is not atomic.
        #[arg(long, value_enum, default_value = "enqueue-after-run")]
        delivery: Delivery,
        /// Message text. It is sent, never logged or echoed. A text that starts
        /// with `-` is accepted; use `--` if it could also be read as a flag.
        #[arg(allow_negative_numbers = true, conflicts_with_all = ["stdin", "file"], required_unless_present_any = ["stdin", "file", "image"])]
        text: Option<String>,
        /// Read the message from standard input until EOF.
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        /// Read the message from a UTF-8 file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Attach a local image. Repeat for up to four images.
        #[arg(long, value_name = "PATH", action = clap::ArgAction::Append)]
        image: Vec<String>,
        /// Return the submission receipt without waiting for a reply.
        #[arg(long)]
        detach: bool,
        /// Deadline in seconds for observing the matching reply.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<String>,
        /// Optional operation ID for retrying this exact intent.
        #[arg(long, value_name = "ID")]
        operation_id: Option<String>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Stream session output from an Agent that supports live watch.
    Watch {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Exit after the first visible output (text or committed message).
        #[arg(long)]
        once: bool,
        /// Exit when Core reports an idle run phase or pending user input.
        #[arg(long, conflicts_with = "once")]
        until_idle: bool,
        /// Stop after this many seconds (decimals allowed, must be non-zero).
        /// `--once` defaults to 15 seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<String>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Wait for native session quiescence or pending input.
    Wait {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Overall deadline in seconds, with millisecond precision.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<String>,
        /// Return exit code 7 when the observation times out.
        #[arg(long)]
        fail_on_timeout: bool,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Interrupt a session.
    Interrupt {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// List currently available source models.
    Models {
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        /// Read the catalog of one shared Agent.
        #[arg(long = "agent", value_name = "AGENT")]
        instance: Option<String>,
    },
    /// Inspect or change a session's model.
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
    /// Inspect or change pending source work.
    Queue {
        #[command(subcommand)]
        action: QueueCommand,
    },
    Approval {
        #[command(subcommand)]
        action: ApprovalArgs,
    },
    Question {
        #[command(subcommand)]
        action: QuestionArgs,
    },
}

impl SessionArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::List {
                host,
                instance,
                all,
                search,
                active,
                attention,
                cwd,
                limit,
            } => (
                Command::Sessions {
                    host: String::new(),
                    instance,
                    all,
                    search,
                    active,
                    attention,
                    cwd,
                    limit,
                },
                host,
            ),
            Self::Create {
                cwd,
                workspace,
                preset,
                session_id,
                instance,
                host,
            } => (
                Command::SessionCreate {
                    host: String::new(),
                    cwd,
                    workspace,
                    preset,
                    session_id,
                    instance,
                },
                host,
            ),
            Self::Show { session, host } => (Command::Sync { session }, host),
            Self::History {
                session,
                cache,
                continuation,
                message,
                max_messages,
                max_bytes,
                host,
            } => (
                Command::History {
                    session,
                    cache,
                    continuation,
                    message,
                    max_messages,
                    max_bytes,
                },
                host,
            ),
            Self::Download {
                reference,
                to,
                force,
                name,
                timeout,
                host,
                session,
            } => (
                Command::SessionDownload {
                    reference,
                    to,
                    force,
                    name,
                    timeout,
                    session,
                },
                host,
            ),
            Self::Fork { session, host } => (Command::SessionFork { session }, host),
            Self::Send {
                session,
                delivery,
                text,
                stdin,
                file,
                image,
                detach,
                timeout,
                operation_id,
                host,
            } => (
                Command::Send {
                    session,
                    delivery,
                    text: text.unwrap_or_default(),
                    stdin,
                    file,
                    image,
                    detach,
                    timeout,
                    operation_id,
                },
                host,
            ),
            Self::Watch {
                session,
                once,
                until_idle,
                timeout,
                host,
            } => (
                Command::Tail {
                    session,
                    once,
                    until_idle,
                    timeout,
                },
                host,
            ),
            Self::Wait {
                session,
                timeout,
                fail_on_timeout,
                host,
            } => (
                Command::Wait {
                    session,
                    timeout,
                    fail_on_timeout,
                },
                host,
            ),
            Self::Interrupt { session, host } => (Command::Interrupt { session }, host),
            Self::Models { host, instance } => (
                Command::Models {
                    host: String::new(),
                    instance,
                },
                host,
            ),
            Self::Model { action } => {
                let (action, host) = action.take_host();
                (Command::Model { action }, host)
            }
            Self::Queue { action } => {
                let (action, host) = action.take_host();
                (Command::Queue { action }, host)
            }
            Self::Approval { action } => action.into_command(),
            Self::Question { action } => action.into_command(),
        }
    }
}

#[derive(Debug, Subcommand)]
enum ApprovalArgs {
    /// List pending tool approvals for a session, or read one approval's state.
    List {
        /// List pending approvals for this session (the default read mode).
        #[arg(value_name = "SESSION_ID", required_unless_present_any = ["request", "host"])]
        session: Option<String>,
        /// Read one approval's live or terminal state by id.
        #[arg(long, value_name = "APPROVAL_ID", conflicts_with = "session")]
        request: Option<String>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Approve a pending tool request.
    Approve {
        #[arg(value_name = "APPROVAL_ID")]
        request: String,
        /// SHA-256 digest shown by the host event.
        #[arg(long, value_name = "DIGEST", requires = "version")]
        digest: Option<String>,
        #[arg(long, value_name = "VERSION", requires = "digest")]
        version: Option<i64>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Reject a pending tool request.
    Reject {
        #[arg(value_name = "APPROVAL_ID")]
        request: String,
        #[arg(long, value_name = "DIGEST", requires = "version")]
        digest: Option<String>,
        #[arg(long, value_name = "VERSION", requires = "digest")]
        version: Option<i64>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
}

impl ApprovalArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::List {
                session,
                request,
                host,
            } => (Command::Approvals { session, request }, host),
            Self::Approve {
                request,
                digest,
                version,
                host,
            } => (
                Command::Approve {
                    request,
                    digest,
                    version,
                },
                host,
            ),
            Self::Reject {
                request,
                digest,
                version,
                host,
            } => (
                Command::Reject {
                    request,
                    digest,
                    version,
                },
                host,
            ),
        }
    }
}

#[derive(Debug, Subcommand)]
enum QuestionArgs {
    /// List pending human questions for a session.
    List {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(long, default_value = "", value_name = "CURSOR")]
        cursor: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Answer one pending question batch interactively, or read answers from --input.
    Answer {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(value_name = "BATCH_ID")]
        batch: String,
        #[arg(long, value_name = "EPOCH", requires_all = ["version", "digest", "phase", "input"])]
        epoch: Option<String>,
        #[arg(long, value_name = "VERSION", requires_all = ["epoch", "digest", "phase", "input"])]
        version: Option<u64>,
        #[arg(long, value_name = "DIGEST", requires_all = ["epoch", "version", "phase", "input"])]
        digest: Option<String>,
        #[arg(long, value_name = "PHASE", requires_all = ["epoch", "version", "digest", "input"])]
        phase: Option<String>,
        #[arg(long, value_name = "FILE")]
        input: Option<PathBuf>,
        /// Stable command identity for explicit cancellation and recovery.
        /// When supplied, recover that command by id before reading the question.
        #[arg(long, value_name = "COMMAND_ID")]
        command_id: Option<String>,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Request cancellation of an in-flight open question answer.
    Cancel {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(long, value_name = "COMMAND_ID")]
        command: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
}

impl QuestionArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::List {
                session,
                cursor,
                host,
            } => (Command::Questions { session, cursor }, host),
            Self::Answer {
                session,
                batch,
                epoch,
                version,
                digest,
                phase,
                input,
                command_id,
                host,
            } => (
                Command::Answer {
                    session,
                    batch,
                    epoch,
                    version,
                    digest,
                    phase,
                    input,
                    command_id,
                },
                host,
            ),
            Self::Cancel {
                session,
                command,
                host,
            } => (Command::QuestionCancel { session, command }, host),
        }
    }
}

/// Store scope for one headless snapshot.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AppStore {
    All,
    Shell,
    Sessions,
    Conversation,
    Management,
    Attachments,
    Diagnostics,
    RemoteBrowser,
}

/// One headless-client journey.
#[derive(Debug, Clone)]
pub enum AppCommand {
    Scenarios,
    Snapshot {
        store: AppStore,
    },
    Sessions,
    Open {
        session: String,
    },
    Models,
    /// Select a model and optional reasoning effort for a session.
    SelectModel {
        provider: String,
        model: String,
        effort: Option<String>,
        session: Option<String>,
    },
    /// Create a new session on the active Host.
    Create {
        cwd: Option<String>,
        agent_preset: Option<String>,
        instance_id: Option<String>,
    },
    /// Fork the open conversation at its latest completed turn.
    Fork,
    /// Load an older committed history page for the open conversation.
    OlderHistory,
    /// Refresh the pending prompt queue for the open conversation.
    Queue,
    /// Interrupt the running turn in the open conversation.
    Interrupt,
    Send {
        text: String,
        delivery: Option<Delivery>,
    },
    Watch {
        seconds: f64,
    },
    Approve {
        approval_id: String,
    },
    Reject {
        approval_id: String,
    },
    Answer {
        batch_id: String,
        answers: Vec<String>,
    },
    /// Acknowledge one pending session activity reminder.
    AckAlert {
        event_id: String,
    },
    Refresh,
}

impl AppCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Scenarios => "app.scenarios",
            Self::Snapshot { .. } => "app.snapshot",
            Self::Sessions => "app.sessions",
            Self::Open { .. } => "app.open",
            Self::Models => "app.models",
            Self::SelectModel { .. } => "app.select-model",
            Self::Create { .. } => "app.create",
            Self::Fork => "app.fork",
            Self::OlderHistory => "app.older-history",
            Self::Queue => "app.queue",
            Self::Interrupt => "app.interrupt",
            Self::Send { .. } => "app.send",
            Self::Watch { .. } => "app.watch",
            Self::Approve { .. } => "app.approve",
            Self::Reject { .. } => "app.reject",
            Self::Answer { .. } => "app.answer",
            Self::AckAlert { .. } => "app.ack-alert",
            Self::Refresh => "app.refresh",
        }
    }

    pub fn session_id_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Open { session } => Some(session),
            Self::SelectModel {
                session: Some(session),
                ..
            } => Some(session),
            _ => None,
        }
    }
}

#[derive(Debug, Subcommand)]
enum AppArgs {
    /// List deterministic scenarios available to the headless client.
    Scenarios,
    /// Print one store snapshot.
    Snapshot {
        /// Store scope to print.
        #[arg(long, value_enum, default_value = "all", value_name = "SCOPE")]
        store: AppStore,
    },
    /// Load the session switcher.
    Sessions,
    /// Open one conversation and start its observation.
    Open {
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Select the Host for this operation.
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Load the model catalog for the open conversation.
    Models,
    /// Select a model and optional reasoning effort for a session.
    SelectModel {
        #[arg(value_name = "PROVIDER")]
        provider: String,
        #[arg(value_name = "MODEL")]
        model: String,
        /// Optional reasoning effort id. Omit to inherit the model default.
        #[arg(long, value_name = "EFFORT")]
        effort: Option<String>,
        /// Target an explicit session id instead of the open conversation.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
    },
    /// Create a new session on the active Host.
    Create {
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        #[arg(long = "agent", value_name = "PRESET")]
        agent_preset: Option<String>,
        #[arg(long = "instance", value_name = "INSTANCE_ID")]
        instance_id: Option<String>,
    },
    /// Fork the open conversation at its latest completed turn.
    Fork,
    /// Load an older committed history page for the open conversation.
    OlderHistory,
    /// Refresh the pending prompt queue for the open conversation.
    Queue,
    /// Interrupt the running turn in the open conversation.
    Interrupt,
    /// Send text through the shared composer.
    Send {
        #[arg(value_name = "TEXT")]
        text: String,
        /// Override the selected delivery mode.
        #[arg(long, value_enum)]
        delivery: Option<Delivery>,
    },
    /// Stream LiveDelta and snapshot events as NDJSON.
    Watch {
        /// Seconds to stream before exiting.
        #[arg(long, default_value_t = 2.0, value_name = "SECONDS")]
        seconds: f64,
    },
    /// Approve one pending approval.
    Approve {
        #[arg(value_name = "APPROVAL_ID")]
        approval_id: String,
    },
    /// Reject one pending approval.
    Reject {
        #[arg(value_name = "APPROVAL_ID")]
        approval_id: String,
    },
    /// Answer one question batch with repeatable ID=LABEL pairs.
    Answer {
        #[arg(value_name = "BATCH_ID")]
        batch_id: String,
        #[arg(long = "answer", value_name = "ID=LABEL")]
        answers: Vec<String>,
    },
    /// Acknowledge one pending session activity reminder.
    AckAlert {
        /// Deterministic event id from `ShellSnapshot.session_alerts`.
        #[arg(long, value_name = "EVENT_ID")]
        event_id: String,
    },
    /// Refresh the shell snapshot.
    Refresh,
}

impl AppArgs {
    fn into_command(self) -> (AppCommand, Option<String>) {
        match self {
            Self::Scenarios => (AppCommand::Scenarios, None),
            Self::Snapshot { store } => (AppCommand::Snapshot { store }, None),
            Self::Sessions => (AppCommand::Sessions, None),
            Self::Open { session, host } => (AppCommand::Open { session }, host),
            Self::Models => (AppCommand::Models, None),
            Self::SelectModel {
                provider,
                model,
                effort,
                session,
            } => (
                AppCommand::SelectModel {
                    provider,
                    model,
                    effort,
                    session,
                },
                None,
            ),
            Self::Create {
                cwd,
                agent_preset,
                instance_id,
            } => (
                AppCommand::Create {
                    cwd,
                    agent_preset,
                    instance_id,
                },
                None,
            ),
            Self::Fork => (AppCommand::Fork, None),
            Self::OlderHistory => (AppCommand::OlderHistory, None),
            Self::Queue => (AppCommand::Queue, None),
            Self::Interrupt => (AppCommand::Interrupt, None),
            Self::Send { text, delivery } => (AppCommand::Send { text, delivery }, None),
            Self::Watch { seconds } => (AppCommand::Watch { seconds }, None),
            Self::Approve { approval_id } => (AppCommand::Approve { approval_id }, None),
            Self::Reject { approval_id } => (AppCommand::Reject { approval_id }, None),
            Self::Answer { batch_id, answers } => (AppCommand::Answer { batch_id, answers }, None),
            Self::AckAlert { event_id } => (AppCommand::AckAlert { event_id }, None),
            Self::Refresh => (AppCommand::Refresh, None),
        }
    }
}

#[derive(Debug, Subcommand)]
enum DeviceArgs {
    /// Revoke this device and clear local authorization material.
    Revoke {
        /// Select the Cloud Host to revoke (WhaleRein Cloud profiles only;
        /// rejected on a Standalone profile).
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
    },
    /// Forget this local identity after revoking its active pairing.
    Forget {
        /// Discard local identity even if server revocation cannot be verified.
        /// The old device must then be removed separately in host settings.
        #[arg(long)]
        local_only: bool,
    },
    /// Rotate this client's key while preserving its client id.
    Rotate,
}

impl DeviceArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::Revoke { host } => (Command::Revoke, host),
            Self::Forget { local_only } => (Command::Forget { local_only }, None),
            Self::Rotate => (Command::RotateDevice, None),
        }
    }
}

#[derive(Debug, Subcommand)]
enum OperationArgs {
    /// List unfinished command identities available for recovery.
    List,
    /// Recover a previously submitted command without repeating the action.
    Recover {
        #[arg(value_name = "REQUEST_ID")]
        request: String,
    },
}

impl OperationArgs {
    fn into_command(self) -> (Command, Option<String>) {
        match self {
            Self::List => (Command::CommandsPending, None),
            Self::Recover { request } => (Command::Recover { request }, None),
        }
    }
}

impl Cli {
    pub(crate) fn into_command(self) -> (Command, Option<String>) {
        self.command.into_command()
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    /// Sign in to the selected WhaleRein Cloud environment in a browser.
    Login {
        environment: Option<LoginEnvironment>,
    },
    /// Verify the account signed in to the selected environment.
    AccountStatus,
    AccountSessions,
    AccountRevokeAllSessions,
    AccountRevokeSession {
        id: String,
    },
    /// List managed client profiles.
    ListProfiles,
    /// Select a named profile.
    UseProfile {
        name: String,
    },
    /// Clear this instance's Cloud sign-in.
    Logout,

    /// Print a shell completion script for this command grammar.
    Completion {
        shell: clap_complete::Shell,
    },

    /// List Hosts for the selected Cloud or Standalone profile.
    Hosts,
    /// Probe one Host and report its authoritative device connection.
    HostStatus {
        host: Option<String>,
    },

    HostShow,
    AgentList,
    AgentShow {
        agent: String,
    },

    /// List sessions on one host.
    Sessions {
        host: String,
        instance: Option<String>,
        all: bool,
        search: Option<String>,
        active: bool,
        attention: bool,
        cwd: Option<String>,
        limit: Option<u32>,
    },

    /// List currently available source models.
    Models {
        host: String,
        instance: Option<String>,
    },

    /// Inspect or change a session's model.
    Model {
        action: ModelAction,
    },

    /// Create or reuse a session on the selected Agent.
    SessionCreate {
        host: String,
        cwd: Option<String>,
        workspace: Option<String>,
        preset: Option<String>,
        session_id: Option<String>,
        instance: Option<String>,
    },

    /// List unfinished command identities available for recovery.
    CommandsPending,

    /// Recover a previously submitted command without repeating the action.
    Recover {
        request: String,
    },

    /// Fork the latest completed turn; the child shares the working directory.
    SessionFork {
        session: String,
    },

    /// Stream session output events.
    Tail {
        session: String,
        /// Exit after the first visible output (text or committed message).
        once: bool,
        /// Exit when Core reports an idle run phase or pending user input.
        until_idle: bool,
        /// Stop after this many seconds (decimals allowed, must be non-zero).
        /// `--once` defaults to 15 seconds.
        timeout: Option<String>,
    },

    /// Wait for native session quiescence or pending input.
    Wait {
        session: String,
        /// Overall deadline in seconds, with millisecond precision.
        timeout: Option<String>,
        /// Return exit code 7 when the observation times out.
        fail_on_timeout: bool,
    },

    /// Show a session's title, Agent, and current status.
    Sync {
        session: String,
    },

    /// Read one bounded page of committed history, newest page first.
    History {
        session: String,
        cache: bool,
        continuation: Option<String>,
        message: Option<String>,
        max_messages: Option<u32>,
        max_bytes: Option<u32>,
    },

    /// Download one verified attachment reference shown by `session history`.
    SessionDownload {
        reference: String,
        to: PathBuf,
        force: bool,
        name: Option<String>,
        timeout: Option<String>,
        session: String,
    },

    /// Send a user message to a session.
    Send {
        session: String,
        /// Delivery mode. start-if-idle checks a sampled state and is not atomic.
        delivery: Delivery,
        /// Message text. It is sent, never logged or echoed. A text that starts
        /// with `-` is accepted; use `--` if it could also be read as a flag.
        text: String,
        stdin: bool,
        file: Option<PathBuf>,
        image: Vec<String>,
        detach: bool,
        timeout: Option<String>,
        operation_id: Option<String>,
    },

    /// List pending tool approvals for a session, or read one approval's state.
    Approvals {
        /// List pending approvals for this session (the default read mode).
        session: Option<String>,
        /// Read one approval's live or terminal state by id.
        request: Option<String>,
    },

    /// List pending human questions for a session.
    Questions {
        session: String,
        cursor: String,
    },

    /// Answer one pending question batch.
    Answer {
        session: String,
        batch: String,
        epoch: Option<String>,
        version: Option<u64>,
        digest: Option<String>,
        phase: Option<String>,
        input: Option<PathBuf>,
        /// Stable command identity for explicit cancellation and recovery.
        /// When supplied, recover that command by id before reading the question.
        command_id: Option<String>,
    },

    /// Request cancellation of an in-flight open question answer.
    QuestionCancel {
        session: String,
        command: String,
    },

    /// Approve a pending tool request.
    Approve {
        request: String,
        /// SHA-256 digest shown by the host event.
        digest: Option<String>,
        version: Option<i64>,
    },

    /// Reject a pending tool request.
    Reject {
        request: String,
        digest: Option<String>,
        version: Option<i64>,
    },

    /// Inspect or change pending source work.
    Queue {
        action: QueueCommand,
    },

    /// Interrupt a session.
    Interrupt {
        session: String,
    },

    /// Revoke this device and clear local authorization material.
    Revoke,

    /// Forget this local identity after revoking its active pairing.
    Forget {
        /// Discard local identity even if server revocation cannot be verified.
        /// The old device must then be removed separately in host settings.
        local_only: bool,
    },

    /// Rotate this client's key while preserving its client id. Every Host
    /// grant is revoked and every Host must be re-paired.
    RotateDevice,

    /// Show the Host runtime snapshot and local unfinished command counts.
    Doctor {
        /// Remove the last failure's local diagnostic metadata.
        clear_diagnostics: bool,
        /// Write the captured redacted diagnostic report. A new file is created
        /// without a second prompt; an existing regular file needs --yes or an
        /// interactive overwrite confirmation.
        export: Option<PathBuf>,
    },
    /// Drive the shared mobile state machine as a headless client.
    App {
        scenario: Option<String>,
        action: AppCommand,
    },
    Connect {
        host: Option<String>,
        invite_stdin: bool,
        fingerprint: Option<String>,
        name: Option<String>,
    },
    DefaultHost {
        host: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum ModelAction {
    /// Read the recorded session choice and source fallback.
    Get {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
    },
    /// Select a session model and attempt to update the source default.
    Set {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
        /// Route the selection through one shared source instance.
        #[arg(long = "agent", value_name = "AGENT")]
        instance: Option<String>,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        effort: Option<String>,
    },
}

impl ModelAction {
    fn take_host(mut self) -> (Self, Option<String>) {
        let host = match &mut self {
            Self::Get { host, .. } => host.take(),
            Self::Set { host, .. } => host.take(),
        };
        (self, host)
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum QueueCommand {
    /// Read the current source queue without activating a cold session.
    List {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
    },
    /// Replace the entire content of an item; attachments are removed.
    Edit {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(long)]
        item: String,
        /// Replacement text. Hyphen-leading text is accepted; use `--` when it
        /// could also be read as a flag.
        #[arg(allow_negative_numbers = true, conflicts_with_all = ["stdin", "file"], required_unless_present_any = ["stdin", "file"])]
        text: Option<String>,
        /// Read the replacement from standard input.
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        /// Read the replacement from a UTF-8 file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
    /// Withdraw one queued item.
    Remove {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(long)]
        item: String,
    },
    /// Promote an eligible item into the currently running turn.
    Steer {
        #[arg(long, value_name = "HOST_ID")]
        host: Option<String>,
        #[arg(value_name = "SESSION_ID")]
        session: String,
        #[arg(long)]
        item: String,
    },
}

impl QueueCommand {
    fn take_host(mut self) -> (Self, Option<String>) {
        let host = match &mut self {
            Self::List { host, .. } => host.take(),
            Self::Edit { host, .. } => host.take(),
            Self::Remove { host, .. } => host.take(),
            Self::Steer { host, .. } => host.take(),
        };
        (self, host)
    }
}

impl Command {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::SessionDownload { session, .. }
            | Self::SessionFork { session }
            | Self::Tail { session, .. }
            | Self::Wait { session, .. }
            | Self::Sync { session }
            | Self::History { session, .. }
            | Self::Send { session, .. }
            | Self::Questions { session, .. }
            | Self::Answer { session, .. }
            | Self::QuestionCancel { session, .. }
            | Self::Interrupt { session } => Some(session),
            Self::Approvals { session, .. } => session.as_deref(),
            Self::Model {
                action: ModelAction::Get { session, .. } | ModelAction::Set { session, .. },
            } => Some(session),
            Self::Queue {
                action:
                    QueueCommand::List { session, .. }
                    | QueueCommand::Edit { session, .. }
                    | QueueCommand::Remove { session, .. }
                    | QueueCommand::Steer { session, .. },
            } => Some(session),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Login { .. } => "login",
            Self::ListProfiles => "profile.list",
            Self::UseProfile { .. } => "profile.use",
            Self::AccountStatus => "status",
            Self::AccountSessions => "account.sessions",
            Self::AccountRevokeAllSessions => "account.revoke-all-sessions",
            Self::AccountRevokeSession { .. } => "account.revoke-session",
            Self::Connect { .. } => "host.connect",
            Self::DefaultHost { .. } => "host.default",
            Self::Logout => "logout",
            Self::Completion { .. } => "completion",
            Self::Hosts => "host.list",
            Self::HostStatus { .. } => "host.status",
            Self::HostShow => "host.show",
            Self::AgentList => "agent.list",
            Self::AgentShow { .. } => "agent.show",
            Self::Sessions { .. } => "session.list",
            Self::Models { .. } => "session.models",
            Self::Model {
                action: ModelAction::Get { .. },
            } => "session.model.get",
            Self::Model {
                action: ModelAction::Set { .. },
            } => "session.model.set",
            Self::SessionCreate { .. } => "session.create",
            Self::SessionFork { .. } => "session.fork",
            Self::CommandsPending => "operation.list",
            Self::Recover { .. } => "operation.recover",
            Self::Tail { .. } => "session.watch",
            Self::Wait { .. } => "session.wait",
            Self::Sync { .. } => "session.show",
            Self::History { .. } => "session.history",
            Self::SessionDownload { .. } => "session.download",
            Self::Send { .. } => "session.send",
            Self::Approvals { .. } => "session.approval.list",
            Self::Questions { .. } => "session.question.list",
            Self::Answer { .. } => "session.question.answer",
            Self::QuestionCancel { .. } => "session.question.cancel",
            Self::Approve { .. } => "session.approval.approve",
            Self::Reject { .. } => "session.approval.reject",
            Self::Interrupt { .. } => "session.interrupt",
            Self::Queue { .. } => "session.queue",
            Self::Revoke => "device.revoke",
            Self::Forget { .. } => "device.forget",
            Self::RotateDevice => "device.rotate",
            Self::Doctor { .. } => "doctor",
            Self::App { action, .. } => action.name(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_commands_select_only_a_leaf_host() {
        let cli = Cli::try_parse_from([
            "whalerein",
            "session",
            "send",
            "s",
            "hello",
            "--host",
            "h",
            "--detach",
        ])
        .unwrap();
        let (command, host) = cli.into_command();
        assert_eq!(host.as_deref(), Some("h"));
        assert!(matches!(command, Command::Send { session, detach: true, .. } if session == "s"));
        assert!(Cli::try_parse_from(["whalerein", "--host", "h", "session", "list"]).is_err());
    }

    #[test]
    fn old_startup_and_flat_commands_are_rejected() {
        for command in [
            "config",
            "profile",
            "pair",
            "hosts",
            "send",
            "account-status",
        ] {
            assert!(
                Cli::try_parse_from(["whalerein", command]).is_err(),
                "{command}"
            );
        }
        for flag in ["--environment", "--data-dir"] {
            assert!(
                Cli::try_parse_from(["whalerein", flag, "value", "status"]).is_err(),
                "{flag}"
            );
        }
    }

    #[test]
    fn connection_can_select_the_sole_cloud_host_but_rejects_conflicting_inputs() {
        assert!(Cli::try_parse_from(["whalerein", "host", "connect", "--invite-stdin"]).is_ok());
        assert!(Cli::try_parse_from(["whalerein", "host", "connect", "h"]).is_ok());
        assert!(Cli::try_parse_from(["whalerein", "host", "connect"]).is_ok());
        assert!(
            Cli::try_parse_from(["whalerein", "host", "connect", "h", "--invite-stdin"]).is_err()
        );
    }

    #[test]
    fn reasoning_is_a_global_opt_in_and_history_selectors_are_exclusive() {
        let (command, _) =
            Cli::try_parse_from(["whalerein", "--show-reasoning", "session", "history", "s"])
                .unwrap()
                .into_command();
        assert!(matches!(command, Command::History { session, .. } if session == "s"));
        assert!(
            Cli::try_parse_from(["whalerein", "session", "history", "s", "--show-reasoning"])
                .is_ok()
        );
        assert!(Cli::try_parse_from([
            "whalerein",
            "session",
            "history",
            "s",
            "--message",
            "m",
            "--continuation",
            "c"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "whalerein",
            "session",
            "history",
            "s",
            "--message",
            "m",
            "--cache"
        ])
        .is_err());
        // A cache-sourced continuation is read with `--cache`; the combination
        // is the only shape that can page older cached history.
        let cached = Cli::try_parse_from([
            "whalerein",
            "session",
            "history",
            "s",
            "--cache",
            "--continuation",
            "c",
        ])
        .unwrap();
        let (command, _) = cached.into_command();
        assert!(matches!(
            command,
            Command::History {
                cache: true,
                continuation: Some(ref token),
                ..
            } if token.as_str() == "c"
        ));
        assert!(Cli::try_parse_from([
            "whalerein",
            "session",
            "download",
            "s",
            "ref",
            "--to",
            "dir",
            "--force",
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["whalerein", "session", "download", "ref"]).is_err());
        // The scoped save action requires the owning session explicitly.
        assert!(
            Cli::try_parse_from(["whalerein", "session", "download", "ref", "--to", "dir",])
                .is_err()
        );
    }

    #[test]
    fn each_group_exposes_the_documented_leaf_commands() {
        let cases: &[(&[&str], &str)] = &[
            (&["login"], "login"),
            (&["logout"], "logout"),
            (&["status"], "status"),
            (&["doctor", "--export", "out.json"], "doctor"),
            (&["host", "list"], "host.list"),
            (&["host", "connect", "host"], "host.connect"),
            (&["host", "default", "host"], "host.default"),
            (&["session", "list", "--host", "host"], "session.list"),
            (
                &["session", "create", "--workspace", "shared"],
                "session.create",
            ),
            (&["session", "show", "id"], "session.show"),
            (&["session", "history", "id"], "session.history"),
            (&["session", "history", "id", "--cache"], "session.history"),
            (
                &[
                    "session",
                    "download",
                    "id",
                    "attachment-ref",
                    "--to",
                    "downloads",
                ],
                "session.download",
            ),
            (&["session", "fork", "id"], "session.fork"),
            (&["session", "watch", "id", "--once"], "session.watch"),
            (&["session", "wait", "id"], "session.wait"),
            (&["session", "interrupt", "id"], "session.interrupt"),
            (&["session", "models"], "session.models"),
            (&["session", "model", "get", "id"], "session.model.get"),
            (
                &[
                    "session",
                    "model",
                    "set",
                    "id",
                    "--provider",
                    "p",
                    "--model",
                    "m",
                ],
                "session.model.set",
            ),
            (&["session", "queue", "list", "id"], "session.queue"),
            (
                &["session", "queue", "edit", "id", "--item", "i", "fixture"],
                "session.queue",
            ),
            (
                &["session", "queue", "remove", "id", "--item", "i"],
                "session.queue",
            ),
            (
                &["session", "queue", "steer", "id", "--item", "i"],
                "session.queue",
            ),
            (
                &["session", "approval", "list", "id"],
                "session.approval.list",
            ),
            (
                &[
                    "session",
                    "approval",
                    "approve",
                    "a",
                    "--digest",
                    "ff",
                    "--version",
                    "1",
                ],
                "session.approval.approve",
            ),
            (
                &[
                    "session",
                    "approval",
                    "reject",
                    "a",
                    "--digest",
                    "ff",
                    "--version",
                    "1",
                ],
                "session.approval.reject",
            ),
            (
                &["session", "question", "list", "id"],
                "session.question.list",
            ),
            (
                &[
                    "session",
                    "question",
                    "answer",
                    "id",
                    "b",
                    "--epoch",
                    "e",
                    "--version",
                    "1",
                    "--digest",
                    "ff",
                    "--phase",
                    "QUESTION_OPEN",
                    "--input",
                    "answer.json",
                ],
                "session.question.answer",
            ),
            (
                &["session", "question", "cancel", "id", "--command", "c"],
                "session.question.cancel",
            ),
            (&["device", "revoke", "--host", "h"], "device.revoke"),
            (&["device", "forget", "--local-only"], "device.forget"),
            (&["operation", "list"], "operation.list"),
            (&["operation", "recover", "id"], "operation.recover"),
        ];
        for (args, expected) in cases {
            let cli =
                Cli::try_parse_from(["whalerein"].into_iter().chain(args.iter().copied())).unwrap();
            let (command, _) = cli.into_command();
            assert_eq!(&command.name(), expected, "{args:?}");
        }
    }

    #[test]
    fn completion_accepts_every_generator_shell() {
        for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
            let (command, host) = Cli::try_parse_from(["whalerein", "completion", shell])
                .unwrap()
                .into_command();
            assert!(host.is_none());
            assert!(
                matches!(command, Command::Completion { shell: parsed } if parsed.to_string() == shell),
                "{shell}"
            );
        }
        assert!(Cli::try_parse_from(["whalerein", "completion"]).is_err());
        assert!(Cli::try_parse_from(["whalerein", "completion", "unknown-shell"]).is_err());
    }

    #[test]
    fn the_session_placeholder_stays_a_positional_value() {
        for args in [
            vec!["session", "show", "-"],
            vec!["session", "history", "-"],
            vec!["session", "interrupt", "-"],
            vec!["session", "send", "-", "hello"],
            vec!["session", "send", "-", "hello", "--detach"],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("whalerein").chain(args.iter().copied()))
                    .is_ok(),
                "{args:?}"
            );
        }
        let (command, _) = Cli::try_parse_from(["whalerein", "session", "send", "-", "hello"])
            .unwrap()
            .into_command();
        assert!(
            matches!(command, Command::Send { session, text, .. } if session == "-" && text == "hello")
        );
        // A dash-prefixed session needs the explicit end-of-options marker.
        assert!(Cli::try_parse_from(["whalerein", "session", "show", "-x"]).is_err());
        let (command, _) = Cli::try_parse_from(["whalerein", "session", "show", "--", "-x"])
            .unwrap()
            .into_command();
        assert!(matches!(command, Command::Sync { session } if session == "-x"));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn delivery_modes_map_onto_the_wire_modes() {
        use whalerein_core::api::DeliveryMode;
        assert_eq!(
            DeliveryMode::from(Delivery::StartIfIdle),
            DeliveryMode::StartIfIdle
        );
        assert_eq!(
            DeliveryMode::from(Delivery::EnqueueAfterRun),
            DeliveryMode::EnqueueAfterRun
        );
        assert_eq!(DeliveryMode::from(Delivery::Steer), DeliveryMode::Steer);
    }

    #[test]
    fn login_environments_map_onto_the_core_environments() {
        use whalerein_core::api::Environment;
        assert_eq!(
            Environment::from(LoginEnvironment::Production),
            Environment::Production
        );
        assert_eq!(
            Environment::from(LoginEnvironment::Staging),
            Environment::Staging
        );
        assert_eq!(
            Environment::from(LoginEnvironment::Local),
            Environment::Local
        );
    }

    #[test]
    fn cloud_account_subcommands_keep_their_stable_names() {
        for (args, name) in [
            (vec!["whalerein", "account", "sessions"], "account.sessions"),
            (
                vec!["whalerein", "account", "revoke-session", "s-1"],
                "account.revoke-session",
            ),
            (
                vec!["whalerein", "account", "revoke-all-sessions"],
                "account.revoke-all-sessions",
            ),
        ] {
            let cli = Cli::try_parse_from(args).expect("fixture arguments parse");
            let (command, host) = cli.into_command();
            assert_eq!(command.name(), name);
            assert!(host.is_none());
        }
    }

    #[test]
    fn app_subcommands_keep_their_stable_names() {
        // The App command names are the `command` value in the JSON envelope,
        // so a rename is a machine-visible contract break.
        for (args, name) in [
            (vec!["whalerein", "app", "scenarios"], "app.scenarios"),
            (vec!["whalerein", "app", "snapshot"], "app.snapshot"),
            (vec!["whalerein", "app", "sessions"], "app.sessions"),
            (vec!["whalerein", "app", "open", "s-1"], "app.open"),
            (vec!["whalerein", "app", "models"], "app.models"),
            (
                vec!["whalerein", "app", "select-model", "p", "m"],
                "app.select-model",
            ),
            (vec!["whalerein", "app", "create"], "app.create"),
            (vec!["whalerein", "app", "fork"], "app.fork"),
            (
                vec!["whalerein", "app", "older-history"],
                "app.older-history",
            ),
            (vec!["whalerein", "app", "queue"], "app.queue"),
            (vec!["whalerein", "app", "interrupt"], "app.interrupt"),
            (vec!["whalerein", "app", "send", "hi"], "app.send"),
            (vec!["whalerein", "app", "watch"], "app.watch"),
            (vec!["whalerein", "app", "approve", "a-1"], "app.approve"),
            (vec!["whalerein", "app", "reject", "a-1"], "app.reject"),
            (vec!["whalerein", "app", "answer", "b-1"], "app.answer"),
            (
                vec!["whalerein", "app", "ack-alert", "--event-id", "e-1"],
                "app.ack-alert",
            ),
            (vec!["whalerein", "app", "refresh"], "app.refresh"),
        ] {
            let cli = Cli::try_parse_from(args).expect("fixture arguments parse");
            let (command, host) = cli.into_command();
            assert_eq!(command.name(), name);
            // `--host` is a leaf selector; the App journey selects its Host
            // through the profile instead.
            assert!(host.is_none());
        }
    }

    #[test]
    fn app_subcommands_preserve_their_typed_arguments() {
        let (command, _) = Cli::try_parse_from([
            "whalerein",
            "app",
            "--scenario",
            "demo",
            "select-model",
            "provider",
            "model",
            "--effort",
            "high",
            "--session",
            "s-1",
        ])
        .unwrap()
        .into_command();
        let Command::App { scenario, action } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        assert_eq!(scenario.as_deref(), Some("demo"));
        match action {
            AppCommand::SelectModel {
                provider,
                model,
                effort,
                session,
            } => {
                assert_eq!(provider, "provider");
                assert_eq!(model, "model");
                assert_eq!(effort.as_deref(), Some("high"));
                assert_eq!(session.as_deref(), Some("s-1"));
            }
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) = Cli::try_parse_from([
            "whalerein",
            "app",
            "create",
            "--cwd",
            "/work",
            "--agent",
            "preset",
            "--instance",
            "agent-1",
        ])
        .unwrap()
        .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::Create {
                cwd,
                agent_preset,
                instance_id,
            } => {
                assert_eq!(cwd.as_deref(), Some("/work"));
                assert_eq!(agent_preset.as_deref(), Some("preset"));
                assert_eq!(instance_id.as_deref(), Some("agent-1"));
            }
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) =
            Cli::try_parse_from(["whalerein", "app", "send", "hello", "--delivery", "steer"])
                .unwrap()
                .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::Send {
                text,
                delivery: Some(Delivery::Steer),
            } => assert_eq!(text, "hello"),
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) = Cli::try_parse_from(["whalerein", "app", "watch", "--seconds", "3.5"])
            .unwrap()
            .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::Watch { seconds } => assert_eq!(seconds, 3.5),
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) = Cli::try_parse_from([
            "whalerein",
            "app",
            "answer",
            "b-1",
            "--answer",
            "q-1=a",
            "--answer",
            "q-2=b",
        ])
        .unwrap()
        .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::Answer { batch_id, answers } => {
                assert_eq!(batch_id, "b-1");
                assert_eq!(answers, ["q-1=a", "q-2=b"]);
            }
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) =
            Cli::try_parse_from(["whalerein", "app", "ack-alert", "--event-id", "event-1"])
                .unwrap()
                .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::AckAlert { event_id } => assert_eq!(event_id, "event-1"),
            other => panic!("unexpected action {other:?}"),
        }

        let (command, _) =
            Cli::try_parse_from(["whalerein", "app", "snapshot", "--store", "shell"])
                .unwrap()
                .into_command();
        let Command::App { action, .. } = command else {
            panic!("app subcommand did not map onto Command::App");
        };
        match action {
            AppCommand::Snapshot {
                store: AppStore::Shell,
            } => {}
            other => panic!("unexpected action {other:?}"),
        }
    }

    #[test]
    fn profile_list_and_session_list_state_filters_parse() {
        let (command, host) = Cli::try_parse_from(["whalerein", "profile", "list"])
            .unwrap()
            .into_command();
        assert!(matches!(command, Command::ListProfiles));
        assert_eq!(command.name(), "profile.list");
        assert!(host.is_none());

        let (active_cmd, _) = Cli::try_parse_from(["whalerein", "session", "list", "--active"])
            .unwrap()
            .into_command();
        assert!(matches!(
            active_cmd,
            Command::Sessions {
                active: true,
                attention: false,
                ..
            }
        ));

        let (attention_cmd, _) =
            Cli::try_parse_from(["whalerein", "session", "list", "--attention"])
                .unwrap()
                .into_command();
        assert!(matches!(
            attention_cmd,
            Command::Sessions {
                active: false,
                attention: true,
                ..
            }
        ));

        assert!(
            Cli::try_parse_from(["whalerein", "session", "list", "--active", "--attention"])
                .is_err()
        );

        // `--cwd` is forwarded to the display filter, not to the Host query.
        let (cwd_cmd, _) = Cli::try_parse_from([
            "whalerein",
            "session",
            "list",
            "--cwd",
            "/work/project/",
            "--limit",
            "3",
        ])
        .unwrap()
        .into_command();
        let Command::Sessions { cwd, limit, .. } = cwd_cmd else {
            panic!("session list did not map onto Command::Sessions");
        };
        assert_eq!(cwd.as_deref(), Some("/work/project/"));
        assert_eq!(limit, Some(3));
    }

    #[test]
    fn session_watch_until_idle_parses_and_conflicts_with_once() {
        let (command, host) =
            Cli::try_parse_from(["whalerein", "session", "watch", "session-1", "--until-idle"])
                .unwrap()
                .into_command();
        assert!(host.is_none());
        assert!(matches!(
            command,
            Command::Tail {
                once: false,
                until_idle: true,
                timeout: None,
                ..
            }
        ));

        // `--once` promises the first visible output; `--until-idle` waits for a
        // session condition. Both in one command have no single meaning.
        assert!(Cli::try_parse_from([
            "whalerein",
            "session",
            "watch",
            "session-1",
            "--once",
            "--until-idle",
        ])
        .is_err());
    }
}
