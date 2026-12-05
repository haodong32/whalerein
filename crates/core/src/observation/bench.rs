//! Content-free observation facts used by the optional benchmark capture.

use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "bench"))]
mod capture;
#[cfg(any(test, feature = "bench"))]
use capture::event_spec;
#[cfg(any(test, feature = "bench"))]
pub use capture::*;

#[cfg(not(any(test, feature = "bench")))]
mod disabled;
#[cfg(not(any(test, feature = "bench")))]
pub use disabled::BenchContext;

/// The process role that owns a boundary. A record may only use an event the
/// manifest assigns to its producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Producer {
    Fixture,
    Dsh,
    Host,
    Core,
    Cli,
    Access,
}

#[cfg(any(test, feature = "bench"))]
impl Producer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixture => "fixture",
            Self::Dsh => "dsh",
            Self::Host => "host",
            Self::Core => "core",
            Self::Cli => "cli",
            Self::Access => "access",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "fixture" => Some(Self::Fixture),
            "dsh" => Some(Self::Dsh),
            "host" => Some(Self::Host),
            "core" => Some(Self::Core),
            "cli" => Some(Self::Cli),
            "access" => Some(Self::Access),
            _ => None,
        }
    }
}

/// Domain separator for a run-local opaque token. Domains never mix: the same
/// raw identifier has a different token in each domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenDomain {
    Session,
    Stream,
    Block,
    Batch,
    Frame,
    Request,
    Watch,
    Connection,
    Object,
    Ordinal,
}

#[cfg(any(test, feature = "bench"))]
impl TokenDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Stream => "stream",
            Self::Block => "block",
            Self::Batch => "batch",
            Self::Frame => "frame",
            Self::Request => "request",
            Self::Watch => "watch",
            Self::Connection => "connection",
            Self::Object => "object",
            Self::Ordinal => "ordinal",
        }
    }
}

// ---------------------------------------------------------------------------
// Typed events
// ---------------------------------------------------------------------------

/// One typed, content-free boundary fact. Serialized as
/// `{"event": "<name>", "data": { ... }}`; no public string map is exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum BenchEvent {
    #[serde(rename = "fixture_clock_check")]
    FixtureClockCheck {
        producer: Producer,
        reading_ns: u64,
        before_ns: u64,
        after_ns: u64,
        clock_source: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "fixture_slot")]
    FixtureSlot {
        slot: u64,
        phase: FixturePhase,
        arm: FixtureArm,
        state: FixtureSlotState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pair: Option<String>,
    },
    #[serde(rename = "fixture_socket_sample")]
    FixtureSocketSample {
        role: SocketRole,
        generation: u64,
        state: SocketSampleState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rtt_us: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retransmits: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gap_ms: Option<u64>,
    },
    #[serde(rename = "fixture_observe")]
    FixtureObserve {
        attempt: String,
        ordinal: u64,
        kind: ObserveKind,
        bytes: u64,
        prefix_bytes: u64,
        correct: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
    },
    #[serde(rename = "fixture_emit")]
    FixtureEmit {
        stream: String,
        attempt: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        bytes: u64,
    },
    #[serde(rename = "fixture_recovery")]
    FixtureRecovery {
        attempt: String,
        milestone: RecoveryMilestone,
        state: MilestoneState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    #[serde(rename = "dsh_callback")]
    DshCallback {
        stream: String,
        attempt: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        bytes: u64,
        native: NativeKind,
    },
    #[serde(rename = "dsh_handoff")]
    DshHandoff {
        stream: String,
        attempt: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        bytes: u64,
    },
    #[serde(rename = "host_enqueue")]
    HostEnqueue {
        stream: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        bytes: u64,
        queue_depth: u64,
        queue_bytes: u64,
    },
    #[serde(rename = "host_coalesce")]
    HostCoalesce {
        stream: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        frames: u64,
        bytes: u64,
    },
    #[serde(rename = "host_dequeue")]
    HostDequeue {
        stream: String,
        block: String,
        seq_start: u64,
        seq_end: u64,
        bytes: u64,
        wait_ns: u64,
    },
    #[serde(rename = "host_publish")]
    HostPublish {
        request: String,
        attempt: u64,
        kind: PublishKind,
        bytes: u64,
        outcome: PublishOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
    },
    #[serde(rename = "host_command")]
    HostCommand {
        request: String,
        attempt: u64,
        stage: CommandStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
    },
    #[serde(rename = "host_subscribe")]
    HostSubscribe {
        connection: String,
        generation: u64,
        outcome: SubscribeOutcome,
    },
    #[serde(rename = "core_receipt")]
    CoreReceipt {
        frame: String,
        kind: ReceiptKind,
        bytes: u64,
        decode: Decode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "core_enqueue")]
    CoreEnqueue {
        frame: String,
        queue_depth: u64,
        queue_bytes: u64,
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<String>,
    },
    #[serde(rename = "core_dequeue")]
    CoreDequeue {
        frame: String,
        wait_ns: u64,
        disposition: DequeueDisposition,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<String>,
    },
    #[serde(rename = "core_delivery")]
    CoreDelivery {
        frame: String,
        delivery: u64,
        kind: DeliveryKind,
        bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch: Option<String>,
    },
    #[serde(rename = "core_join")]
    CoreJoin {
        watch: String,
        connection: String,
        generation: u64,
        milestone: JoinMilestone,
    },
    #[serde(rename = "core_sync")]
    CoreSync {
        request: String,
        page: u64,
        messages: u64,
        bytes: u64,
        verified: bool,
    },
    #[serde(rename = "core_command")]
    CoreCommand {
        request: String,
        attempt: u64,
        stage: CommandStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "cli_write")]
    CliWrite {
        delivery: u64,
        ordinal: u64,
        bytes: u64,
        outcome: WriteOutcome,
        flush: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq_end: Option<u64>,
    },
    #[serde(rename = "cli_request")]
    CliRequest {
        request: String,
        attempt: u64,
        kind: RequestKind,
        stage: CliRequestStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    #[serde(rename = "access_query")]
    AccessQuery {
        request: String,
        attempt: u64,
        route: AccessRoute,
        stage: AccessQueryStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },
    #[serde(rename = "access_command")]
    AccessCommand {
        request: String,
        attempt: u64,
        stage: CommandStage,
        durable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },
    #[serde(rename = "access_relay")]
    AccessRelay {
        request: String,
        object_op: String,
        stage: RelayStage,
        route: AccessRoute,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<CommandOutcome>,
    },
    #[serde(rename = "access_notice")]
    AccessNotice {
        connection: String,
        generation: u64,
        role: SocketRole,
        stage: AccessNoticeStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<SubscribeOutcome>,
    },
    #[serde(rename = "access_transport")]
    AccessTransport {
        connection: String,
        generation: u64,
        role: SocketRole,
        direction: TransportDirection,
        bytes: u64,
        outcome: TransportOutcome,
    },
}

#[cfg(any(test, feature = "bench"))]
impl BenchEvent {
    pub fn name(&self) -> &'static str {
        match self {
            Self::FixtureClockCheck { .. } => "fixture_clock_check",
            Self::FixtureSlot { .. } => "fixture_slot",
            Self::FixtureSocketSample { .. } => "fixture_socket_sample",
            Self::FixtureObserve { .. } => "fixture_observe",
            Self::FixtureEmit { .. } => "fixture_emit",
            Self::FixtureRecovery { .. } => "fixture_recovery",
            Self::DshCallback { .. } => "dsh_callback",
            Self::DshHandoff { .. } => "dsh_handoff",
            Self::HostEnqueue { .. } => "host_enqueue",
            Self::HostCoalesce { .. } => "host_coalesce",
            Self::HostDequeue { .. } => "host_dequeue",
            Self::HostPublish { .. } => "host_publish",
            Self::HostCommand { .. } => "host_command",
            Self::HostSubscribe { .. } => "host_subscribe",
            Self::CoreReceipt { .. } => "core_receipt",
            Self::CoreEnqueue { .. } => "core_enqueue",
            Self::CoreDequeue { .. } => "core_dequeue",
            Self::CoreDelivery { .. } => "core_delivery",
            Self::CoreJoin { .. } => "core_join",
            Self::CoreSync { .. } => "core_sync",
            Self::CoreCommand { .. } => "core_command",
            Self::CliWrite { .. } => "cli_write",
            Self::CliRequest { .. } => "cli_request",
            Self::AccessQuery { .. } => "access_query",
            Self::AccessCommand { .. } => "access_command",
            Self::AccessRelay { .. } => "access_relay",
            Self::AccessNotice { .. } => "access_notice",
            Self::AccessTransport { .. } => "access_transport",
        }
    }

    /// Producer roles allowed to emit this event.
    pub fn producers(&self) -> &'static [Producer] {
        event_spec(self.name()).expect("every typed event has a spec")
    }
}

// Shared enums. Names match the checked-in manifest exactly.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixturePhase {
    Warmup,
    Measured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureArm {
    Idle,
    Bulk,
    Watch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureSlotState {
    Planned,
    Started,
    MeasurementEntered,
    Finished,
    SetupFailed,
    Interrupted,
    NotStarted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketRole {
    Host,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketSampleState {
    Sampled,
    Idle,
    Unsupported,
    Replaced,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveKind {
    Preview,
    Replace,
    Reset,
    Terminal,
    Duplicate,
    Hidden,
    Integrity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryMilestone {
    BlackoutStart,
    LinkRestored,
    Subscribed,
    ChannelReady,
    WatchReady,
    FirstUpdate,
    FirstVisible,
    CaughtUp,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneState {
    Observed,
    Missed,
    Inapplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeKind {
    AssistantPreview,
    AssistantMessage,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishKind {
    Result,
    Event,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishOutcome {
    Accepted,
    Failed,
    Timeout,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStage {
    Admit,
    Receipt,
    Recover,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    Ok,
    Error,
    Expired,
    Timeout,
    Late,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscribeOutcome {
    Subscribed,
    Replaced,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    Event,
    Result,
    History,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decode {
    Ok,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DequeueDisposition {
    Applied,
    Duplicate,
    Stale,
    WaitingGap,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    Preview,
    Message,
    AttemptEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinMilestone {
    Subscribed,
    ChannelReady,
    WatchReady,
    FirstUpdate,
    FirstVisiblePrefix,
    CaughtUp,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteOutcome {
    Success,
    Partial,
    Failed,
    Reversed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Query,
    Command,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliRequestStage {
    Invoke,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessRoute {
    Inline,
    Reference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessQueryStage {
    Admit,
    Forward,
    Reply,
    Expire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayStage {
    Stage,
    Upload,
    Finish,
    Fetch,
    Verify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessNoticeStage {
    Subscribe,
    Ready,
    Disconnect,
}

/// Direction of one Access transport delivery. The direct live route carries
/// no Access application stage, so its transit is named by endpoint role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportDirection {
    HostToBroker,
    BrokerToClient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportOutcome {
    Ok,
    Failed,
    Dropped,
}

/// Tokenized stream/block/sequence facts of one decrypted live frame.
///
/// This is the identity a per-increment waterfall joins on: the same source
/// range reaches the native callback, Host queue/publish, Core receipt and
/// delivery, and the CLI write stamp. All identities are run-local HMAC
/// tokens; the batch token is derived from the raw
/// `<stream>:<seq_start>:<seq_end>` range so a coalesced or split frame keeps
/// one stable identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameRange {
    pub stream: String,
    /// Absent when the frame names no block (for example a started or ended
    /// attempt).
    pub block: Option<String>,
    pub seq_start: u64,
    pub seq_end: u64,
    pub batch: String,
}

impl FrameRange {
    /// Derive range facts from a decrypted session update. Only a live frame
    /// with a usable attempt identity and an inclusive sequence range yields
    /// facts; a result, history or command frame stays absent rather than
    /// inventing one.
    pub fn from_update(
        bench: &BenchContext,
        update: &whalerein_proto::SessionUpdate,
    ) -> Option<Self> {
        match update.payload.as_ref()? {
            whalerein_proto::session_update::Payload::Live(frame) => Self::from_frame(bench, frame),
            _ => None,
        }
    }

    /// Derive range facts from one decrypted live frame. A disabled context
    /// yields nothing, so `off` and `aggregate` never pay for a token.
    pub fn from_frame(bench: &BenchContext, frame: &whalerein_proto::LiveFrame) -> Option<Self> {
        if !bench.enabled() {
            return None;
        }
        let attempt = frame.attempt.as_ref()?;
        // `first_seq == 0` and a reversed range are not a usable increment:
        // Core rejects such a frame, so a fact must not claim one either.
        if attempt.attempt_id.is_empty() || frame.first_seq == 0 || frame.last_seq < frame.first_seq
        {
            return None;
        }
        Some(Self {
            stream: bench.token(TokenDomain::Stream, &attempt.attempt_id),
            block: (!frame.block_id.is_empty())
                .then(|| bench.token(TokenDomain::Block, &frame.block_id)),
            seq_start: frame.first_seq,
            seq_end: frame.last_seq,
            batch: bench.token(
                TokenDomain::Batch,
                &format!(
                    "{}:{}:{}",
                    attempt.attempt_id, frame.first_seq, frame.last_seq
                ),
            ),
        })
    }
}

/// Stable opaque frame identity derived from an authenticated event envelope.
/// The raw channel/nonce pair never leaves this function.
pub(crate) fn event_frame_identity(envelope: &whalerein_proto::EventEnvelope) -> String {
    format!(
        "{}:{}:{}:{}",
        envelope.host_id,
        envelope.device_id,
        envelope.channel_id,
        hex::encode(&envelope.nonce)
    )
}

#[cfg(test)]
mod tests;
