//! Independent, bounded committed-history reads.
//!
//! One public path serves a latest-first page and an exact committed-message
//! read. Online reads own their request budget and never create a watch lease,
//! WebSocket subscription or cache write. Cache reads use the existing encrypted
//! cache reader and are served locally.
use crate::api::{Core, CoreError, CoreResult};
use crate::conversation::{ConversationMessage, ToolActivities, ToolActivity};
use crate::observation::bench::{BenchEvent, TokenDomain};
use crate::session::SessionKey;
use crate::sync::{validate_batch, validate_message};
use base64::Engine;
use prost::Message;
use serde::{Deserialize, Serialize};
use whalerein_proto::{
    request_payload, response_payload, CommittedMessageRef, HistoryPageSelection, HistoryRead,
    RequestPayload,
};

const DEFAULT_MAX_MESSAGES: u32 = 100;
const MAX_PAGE_MESSAGES: u32 = 1000;
const DEFAULT_MAX_BYTES: u32 = 384 * 1024;
const MAX_PAGE_BYTES: u32 = 1024 * 1024;
/// Continuations are a bounded, user-facing continuation, never an
/// authorization token. Expiry forces an explicit restart instead of silently
/// walking a changed cut.
const CONTINUATION_TTL_MS: i64 = 60 * 60 * 1000;
/// Decoded JSON payload budget for one Core-owned history token.
///
/// A continuation carries two history cursors and a reference carries its
/// opaque source locator; WIRE bounds each cursor/locator at 4096 bytes and the
/// surrounding scope at its own identifier bounds. Printable characters such
/// as quotes and backslashes double under JSON escaping, so the payload budget
/// must exceed a single field's bound.
const MAX_TOKEN_PAYLOAD_BYTES: usize = 24 * 1024;
/// Maximum printable token length accepted or produced for that payload.
const MAX_TOKEN_CHARS: usize = 32 * 1024;

#[cfg(test)]
thread_local! {
    /// Test-only switch used by the isolated first-history comparator.
    static BROAD_FIRST_PAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn set_broad_first_page(enabled: bool) {
    BROAD_FIRST_PAGE.with(|flag| flag.set(enabled));
}

/// Requested history source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HistoryMode {
    #[default]
    Source,
    Cache,
}

/// Concrete source of a returned page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Online,
    Cache,
}

impl HistorySource {
    fn as_wire(self) -> i32 {
        match self {
            Self::Online => whalerein_proto::HistorySource::Online as i32,
            Self::Cache => whalerein_proto::HistorySource::Cache as i32,
        }
    }

    /// Resolve the source attested by one online history response.
    ///
    /// An unknown enum value means the peer speaks a newer contract and is a
    /// terminal upgrade error. A known value other than `ONLINE` cannot attest
    /// an online read and remains an invalid or mismatched payload.
    pub(crate) fn online_from_wire(value: i32) -> CoreResult<Self> {
        match whalerein_proto::HistorySource::try_from(value) {
            Ok(whalerein_proto::HistorySource::Online) => Ok(Self::Online),
            Ok(whalerein_proto::HistorySource::Cache) => {
                Err(CoreError::Security("history source mismatch".into()))
            }
            Ok(whalerein_proto::HistorySource::Unspecified) => {
                Err(CoreError::Security("invalid history source".into()))
            }
            Err(_) => Err(CoreError::ProtocolIncompatible),
        }
    }
}

/// One latest-first bounded page request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPageRequest {
    pub session: SessionKey,
    pub mode: HistoryMode,
    pub continuation: Option<HistoryContinuation>,
    pub max_messages: u32,
    pub max_bytes: u32,
}

impl HistoryPageRequest {
    pub fn new(session: SessionKey) -> Self {
        Self {
            session,
            mode: HistoryMode::Source,
            continuation: None,
            max_messages: DEFAULT_MAX_MESSAGES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
    pub fn cache(mut self) -> Self {
        self.mode = HistoryMode::Cache;
        self
    }
    pub fn continuation(mut self, continuation: HistoryContinuation) -> Self {
        self.continuation = Some(continuation);
        self
    }
}

/// One returned page. Messages are chronological Source order within the page;
/// later pages step toward older history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub source: HistorySource,
    pub projection: String,
    pub complete: bool,
    pub messages: Vec<ConversationMessage>,
    pub activities: Vec<ToolActivity>,
    pub continuation: Option<HistoryContinuation>,
}

/// Core-owned opaque continuation. It binds the validated Host/session scope,
/// projection, fixed cut, next position and read source. Consumers never parse
/// it; a wrong-scope, expired, projection-mismatched or non-progressing value
/// fails with `snapshot_required`.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryContinuation {
    token: String,
}

impl std::fmt::Debug for HistoryContinuation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HistoryContinuation(..)")
    }
}

impl std::fmt::Display for HistoryContinuation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.token)
    }
}

impl std::str::FromStr for HistoryContinuation {
    type Err = CoreError;
    fn from_str(value: &str) -> CoreResult<Self> {
        if value.is_empty() || value.len() > MAX_TOKEN_CHARS {
            return Err(CoreError::InvalidInput(
                "invalid history continuation".into(),
            ));
        }
        Ok(Self {
            token: value.to_owned(),
        })
    }
}

impl Serialize for HistoryContinuation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.token)
    }
}

impl<'de> Deserialize<'de> for HistoryContinuation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// A scoped canonical committed-message reference. Resolve it through
/// [`Core::history_message`]; message bodies stay in history.
#[derive(Clone, PartialEq, Eq)]
pub struct MessageReference {
    session: SessionKey,
    message_id: String,
    source_locator: String,
    projection_id: String,
}

impl std::fmt::Debug for MessageReference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MessageReference(..)")
    }
}

impl MessageReference {
    pub fn new(
        session: SessionKey,
        message_id: impl Into<String>,
        source_locator: impl Into<String>,
        projection_id: impl Into<String>,
    ) -> CoreResult<Self> {
        let message_id = message_id.into();
        let source_locator = source_locator.into();
        let projection_id = projection_id.into();
        if message_id.is_empty() || message_id.len() > 512 {
            return Err(CoreError::InvalidInput("invalid message identity".into()));
        }
        if source_locator.is_empty() || source_locator.len() > 4096 {
            return Err(CoreError::InvalidInput("invalid message locator".into()));
        }
        if projection_id.is_empty() || projection_id.len() > 128 {
            return Err(CoreError::InvalidInput("invalid content projection".into()));
        }
        Ok(Self {
            session,
            message_id,
            source_locator,
            projection_id,
        })
    }

    pub fn session(&self) -> &SessionKey {
        &self.session
    }
    pub fn message_id(&self) -> &str {
        &self.message_id
    }
    pub fn projection_id(&self) -> &str {
        &self.projection_id
    }
    /// Source-provided locator needed to reconstruct this exact reference.
    /// It is opaque to callers and never contains message content.
    pub fn source_locator(&self) -> &str {
        &self.source_locator
    }

    pub(crate) fn from_committed(
        session: &SessionKey,
        committed: &CommittedMessageRef,
    ) -> CoreResult<Self> {
        let wire_session = committed
            .session
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing committed session scope".into()))?;
        if wire_session.host_id != session.host_id || wire_session.session_id != session.session_id
        {
            return Err(CoreError::Security(
                "committed message scope mismatch".into(),
            ));
        }
        Self::new(
            session.clone(),
            committed.message_id.clone(),
            committed.source_locator.clone(),
            committed.projection_id.clone(),
        )
        .map_err(|_| CoreError::Security("invalid committed message reference".into()))
    }

    fn wire(&self) -> CommittedMessageRef {
        CommittedMessageRef {
            session: Some((&self.session).into()),
            message_id: self.message_id.clone(),
            source_locator: self.source_locator.clone(),
            projection_id: self.projection_id.clone(),
        }
    }

    /// Opaque user-facing token for `--message` and JSON output.
    pub fn to_token(&self) -> String {
        let payload = ReferencePayload {
            v: 1,
            host: self.session.host_id.clone(),
            session: self.session.session_id.clone(),
            projection: self.projection_id.clone(),
            message_id: self.message_id.clone(),
            locator: self.source_locator.clone(),
            issued_at_unix_ms: crate::util::now_unix_ms(),
        };
        encode_token(REFERENCE_DOMAIN, &payload)
    }
}

impl std::fmt::Display for MessageReference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.to_token())
    }
}

impl std::str::FromStr for MessageReference {
    type Err = CoreError;
    fn from_str(value: &str) -> CoreResult<Self> {
        let payload: ReferencePayload = decode_token(REFERENCE_DOMAIN, value)?;
        if payload.v != 1 {
            return Err(CoreError::InvalidInput("invalid message reference".into()));
        }
        let session = SessionKey::new(payload.host, payload.session)?;
        Self::new(
            session,
            payload.message_id,
            payload.locator,
            payload.projection,
        )
    }
}

impl Serialize for MessageReference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_token())
    }
}

impl<'de> Deserialize<'de> for MessageReference {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

const CONTINUATION_DOMAIN: &str = "whalerein.history.continuation.v1";
const REFERENCE_DOMAIN: &str = "whalerein.history.reference.v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContinuationPayload {
    v: u8,
    host: String,
    session: String,
    projection: String,
    cut: String,
    next: String,
    source: String,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    install: String,
    issued_at_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReferencePayload {
    v: u8,
    host: String,
    session: String,
    projection: String,
    message_id: String,
    locator: String,
    issued_at_unix_ms: i64,
}

fn encode_token<T: Serialize>(domain: &str, payload: &T) -> String {
    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    let digest = crate::util::sha256(
        [domain.as_bytes(), b"\0", bytes.as_slice()]
            .concat()
            .as_slice(),
    );
    format!(
        "whr1.{}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes),
        hex::encode(digest)
    )
}

fn decode_token<T: for<'de> Deserialize<'de>>(domain: &str, token: &str) -> CoreResult<T> {
    if token.is_empty() || token.len() > MAX_TOKEN_CHARS {
        return Err(CoreError::InvalidInput("invalid history token".into()));
    }
    let mut parts = token.split('.');
    let prefix = parts.next();
    let body = parts.next();
    let digest = parts.next();
    if prefix != Some("whr1") || parts.next().is_some() {
        return Err(CoreError::InvalidInput("invalid history token".into()));
    }
    let (body, digest) = body
        .zip(digest)
        .ok_or_else(|| CoreError::InvalidInput("invalid history token".into()))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| CoreError::InvalidInput("invalid history token".into()))?;
    if bytes.len() > MAX_TOKEN_PAYLOAD_BYTES {
        return Err(CoreError::InvalidInput("invalid history token".into()));
    }
    let expected = hex::encode(crate::util::sha256(
        [domain.as_bytes(), b"\0", bytes.as_slice()]
            .concat()
            .as_slice(),
    ));
    if expected != digest {
        return Err(CoreError::InvalidInput("invalid history token".into()));
    }
    let payload: T = serde_json::from_slice(&bytes)
        .map_err(|_| CoreError::InvalidInput("invalid history token".into()))?;
    Ok(payload)
}

fn snapshot_required(message: &str) -> CoreError {
    CoreError::Api {
        code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
        message: message.into(),
    }
}

pub(crate) fn bounded(max_messages: u32, max_bytes: u32) -> (u32, u32) {
    (
        max_messages.clamp(1, MAX_PAGE_MESSAGES),
        max_bytes.clamp(1, MAX_PAGE_BYTES),
    )
}

struct ContinuationBinding {
    projection: String,
    cut: String,
    next: String,
    source: HistorySource,
    generation: u64,
    install: String,
}

impl Core {
    fn history_diagnostic(&self, stage: &'static str, outcome: &'static str, code: &str) {
        self.diagnostics.record_stage("core", stage, outcome, code);
    }

    fn continuation_from_token(
        &self,
        token: &HistoryContinuation,
        session: &SessionKey,
        mode: HistoryMode,
    ) -> CoreResult<ContinuationBinding> {
        let payload: ContinuationPayload = decode_token(CONTINUATION_DOMAIN, &token.token)
            .map_err(|_| {
                self.history_diagnostic("history_continuation", "rejected", "invalid_continuation");
                snapshot_required("history continuation is invalid")
            })?;
        let age = crate::util::now_unix_ms().saturating_sub(payload.issued_at_unix_ms);
        if payload.v != 1
            || !(0..=CONTINUATION_TTL_MS).contains(&age)
            || payload.host != session.host_id
            || payload.session != session.session_id
        {
            self.history_diagnostic("history_continuation", "rejected", "invalid_continuation");
            return Err(snapshot_required(
                "history continuation has expired or changed scope",
            ));
        }
        let source = match payload.source.as_str() {
            "online" => HistorySource::Online,
            "cache" => HistorySource::Cache,
            _ => {
                self.history_diagnostic("history_continuation", "rejected", "invalid_continuation");
                return Err(snapshot_required(
                    "history continuation has an invalid source",
                ));
            }
        };
        if (mode == HistoryMode::Source) != (source == HistorySource::Online)
            || payload.projection.is_empty()
            || payload.projection.len() > 128
            || payload.cut.is_empty()
            || payload.cut.len() > 4096
            || payload.next.is_empty()
            || payload.next.len() > 4096
        {
            self.history_diagnostic("history_continuation", "rejected", "invalid_continuation");
            return Err(snapshot_required("history continuation is incomplete"));
        }
        Ok(ContinuationBinding {
            projection: payload.projection,
            cut: payload.cut,
            next: payload.next,
            source,
            generation: payload.generation,
            install: payload.install,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn page_continuation(
        &self,
        session: &SessionKey,
        projection: &str,
        cut: &str,
        next: &str,
        source: HistorySource,
        generation: u64,
        install: &str,
    ) -> CoreResult<HistoryContinuation> {
        if next.is_empty() {
            return Err(snapshot_required("history pagination did not progress"));
        }
        let payload = ContinuationPayload {
            v: 1,
            host: session.host_id.clone(),
            session: session.session_id.clone(),
            projection: projection.to_owned(),
            cut: cut.to_owned(),
            next: next.to_owned(),
            source: match source {
                HistorySource::Online => "online".into(),
                HistorySource::Cache => "cache".into(),
            },
            generation,
            install: install.to_owned(),
            issued_at_unix_ms: crate::util::now_unix_ms(),
        };
        Ok(HistoryContinuation {
            token: encode_token(CONTINUATION_DOMAIN, &payload),
        })
    }

    /// Read one latest-first bounded page over the single `HistoryRead` path.
    pub async fn history_page(&self, request: &HistoryPageRequest) -> CoreResult<HistoryPage> {
        self.authorized_session(&request.session)?;
        let (max_messages, max_bytes) = bounded(request.max_messages, request.max_bytes);
        let result = match request.mode {
            HistoryMode::Source => {
                let max_bytes =
                    max_bytes.min(self.inline_history_byte_budget(&request.session.host_id));
                self.history_page_online(request, max_messages, max_bytes, None)
                    .await
                    .map(|(page, _)| page)
            }
            HistoryMode::Cache => self.history_page_cache(request, max_messages, max_bytes),
        };
        match &result {
            Ok(page) => {
                let bench = self.diagnostics.bench();
                bench.emit(BenchEvent::CoreSync {
                    request: bench.token(
                        TokenDomain::Request,
                        &format!(
                            "{}:{}:history",
                            request.session.host_id, request.session.session_id
                        ),
                    ),
                    page: 1,
                    messages: page.messages.len() as u64,
                    bytes: 0,
                    verified: page.source == HistorySource::Online && page.complete,
                });
                self.history_diagnostic("history_page", "succeeded", "none");
            }
            Err(error) => self.history_diagnostic("history_page", "failed", error.code()),
        }
        result
    }

    /// Largest first visible page that can travel inline on the WebSocket reply
    /// lane. The packet includes the HostResult envelope, HistoryPage and
    /// batch framing, so only the remainder is available to committed
    /// messages. Later pages and bulk synchronization keep their caller bound.
    #[cfg(test)]
    fn broad_first_page() -> bool {
        BROAD_FIRST_PAGE.with(|flag| flag.get())
    }

    /// Single transport-aligned inline byte budget for every online history
    /// read (first page, older continuation pages, exact message reads, forward
    /// repair, and sync). The packet includes the HostResult envelope,
    /// HistoryPage, and batch framing, so only the remainder is available to
    /// committed messages.
    pub(crate) fn inline_history_byte_budget(&self, host_id: &str) -> u32 {
        #[cfg(test)]
        if Self::broad_first_page() {
            // Test-only comparator mode: reproduce the pre-change page target so
            // the isolated comparison can measure both packings on the same
            // seeded history. Production never selects this.
            return MAX_PAGE_BYTES;
        }
        let local = self.transport_budget();
        let receive = self.runtime.host_receive(host_id).unwrap_or(local);
        let packet = local.packet_bytes.min(receive.packet_bytes);
        let overhead = local.packet_overhead_bytes.max(4 * 1024);
        packet.saturating_sub(overhead).clamp(1024, MAX_PAGE_BYTES)
    }

    /// Read the first reverse page at the exact forward position established
    /// by WatchReady. The Source validates and echoes that opaque position.
    pub(crate) async fn history_page_at(
        &self,
        request: &HistoryPageRequest,
        projection: &str,
        cut: &str,
    ) -> CoreResult<(HistoryPage, whalerein_proto::HistoryPage)> {
        self.authorized_session(&request.session)?;
        if projection.is_empty() || projection.len() > 128 || cut.is_empty() || cut.len() > 4096 {
            return Err(snapshot_required("invalid watch history position"));
        }

        let (max_messages, max_bytes) = bounded(request.max_messages, request.max_bytes);
        let max_bytes = max_bytes.min(self.inline_history_byte_budget(&request.session.host_id));
        self.history_page_online(request, max_messages, max_bytes, Some((projection, cut)))
            .await
    }

    async fn history_page_online(
        &self,
        request: &HistoryPageRequest,
        max_messages: u32,
        max_bytes: u32,
        watch_cut: Option<(&str, &str)>,
    ) -> CoreResult<(HistoryPage, whalerein_proto::HistoryPage)> {
        let binding = match &request.continuation {
            Some(continuation) => Some(self.continuation_from_token(
                continuation,
                &request.session,
                HistoryMode::Source,
            )?),
            None => None,
        };
        let before_cursor = binding
            .as_ref()
            .map(|binding| binding.next.clone())
            .unwrap_or_default();
        let cut_cursor = binding
            .as_ref()
            .map(|binding| binding.cut.clone())
            .unwrap_or_else(|| watch_cut.map_or(String::new(), |(_, cut)| cut.to_owned()));
        let read = HistoryRead {
            session_id: request.session.session_id.clone(),
            snapshot: false,
            after_cursor: String::new(),
            cut_cursor,
            max_bytes,
            max_messages,
            page: Some(HistoryPageSelection { before_cursor }),
            exact: None,
            continuation: String::new(),
            source: HistorySource::Online.as_wire(),
        };
        let response = self
            .query(
                &request.session.host_id,
                RequestPayload {
                    payload: Some(request_payload::Payload::ReadHistory(read)),
                },
            )
            .await?;
        let Some(response_payload::Payload::HistoryPage(page)) = response.payload else {
            return Err(CoreError::ProtocolIncompatible);
        };
        if let Some((projection, cut)) = watch_cut {
            Self::validate_watch_cut(&page, projection, cut)?;
        }
        let normalized = self.normalize_page(&request.session, &page, binding, max_messages)?;
        Ok((normalized, page))
    }

    fn validate_watch_cut(
        page: &whalerein_proto::HistoryPage,
        projection: &str,
        cut: &str,
    ) -> CoreResult<()> {
        if !cut.is_empty()
            && page.projection_id == projection
            && page.cut_cursor == cut
            && page
                .batch
                .as_ref()
                .is_some_and(|batch| batch.to_cursor == cut)
        {
            return Ok(());
        }
        Err(snapshot_required(
            "history page does not attest the watch position",
        ))
    }

    pub(crate) fn cached_recent_page(
        &self,
        request: &HistoryPageRequest,
        page: &whalerein_proto::HistoryPage,
    ) -> CoreResult<HistoryPage> {
        let (count, budget) = bounded(request.max_messages, request.max_bytes);
        let batch = page
            .batch
            .as_ref()
            .ok_or_else(|| CoreError::Cache("missing cached history batch".into()))?;
        let mut page = page.clone();
        let window = page.batch.as_mut().expect("validated recent history batch");
        let mut bytes = 0;
        let len = batch
            .changes
            .iter()
            .rev()
            .take(count as usize)
            .take_while(|change| {
                bytes += change.encoded_len();
                bytes <= budget as usize
            })
            .count();
        if len == 0 && !batch.changes.is_empty() {
            return Err(CoreError::Api {
                code: Some(whalerein_proto::ErrorCode::PayloadTooLarge),
                message: "cached message exceeds the page budget".into(),
            });
        }
        if len < window.changes.len() {
            window.changes.drain(..window.changes.len() - len);
            page.complete = false;
        }
        // Persisted forward progress and reverse continuation have separate
        // positions. Recent-only cache cannot supply additional offline rows.
        let complete = page.complete;
        page.complete = true;
        let mut result = self.normalize_page(&request.session, &page, None, count)?;
        result.source = HistorySource::Cache;
        result.complete = complete;
        Ok(result)
    }

    fn normalize_page(
        &self,
        session: &SessionKey,
        page: &whalerein_proto::HistoryPage,
        binding: Option<ContinuationBinding>,
        max_messages: u32,
    ) -> CoreResult<HistoryPage> {
        if page.session.as_ref() != Some(&whalerein_proto::SessionKey::from(session)) {
            return Err(CoreError::Security("history scope mismatch".into()));
        }
        HistorySource::online_from_wire(page.source)?;
        if page.projection_id.is_empty() || page.projection_id.len() > 128 {
            return Err(self.projection_reset());
        }
        let batch = page
            .batch
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing history batch".into()))?;
        validate_batch(batch)?;
        if batch.projection_id != page.projection_id {
            return Err(self.projection_reset());
        }
        if page.cut_cursor.is_empty() || page.cut_cursor.len() > 4096 {
            return Err(CoreError::Security("invalid history cut".into()));
        }
        if let Some(binding) = &binding {
            if binding.source != HistorySource::Online {
                return Err(self.projection_reset());
            }
            if binding.projection != page.projection_id {
                return Err(self.projection_reset());
            }
            if binding.cut != page.cut_cursor || batch.to_cursor != page.cut_cursor {
                return Err(snapshot_required("history cut changed"));
            }
            if batch.from_cursor.is_empty() || batch.from_cursor == binding.next {
                return Err(snapshot_required("history continuation did not progress"));
            }
        }
        let mut messages = Vec::with_capacity(batch.changes.len());
        for change in &batch.changes {
            let message = change
                .message
                .as_ref()
                .ok_or_else(|| CoreError::Security("missing history message".into()))?;
            validate_message(message)?;
            messages.push(message.clone().into());
        }
        if messages.len() > max_messages as usize {
            return Err(CoreError::Api {
                code: Some(whalerein_proto::ErrorCode::PayloadTooLarge),
                message: "history page exceeded its bound".into(),
            });
        }
        let mut activities = ToolActivities::default();
        activities.absorb(
            messages
                .iter()
                .flat_map(ConversationMessage::tool_activities),
        );
        let continuation = if page.complete {
            None
        } else {
            if batch.from_cursor.is_empty() {
                return Err(snapshot_required(
                    "history continuation position is missing",
                ));
            }
            Some(self.page_continuation(
                session,
                &page.projection_id,
                &page.cut_cursor,
                &batch.from_cursor,
                HistorySource::Online,
                0,
                "",
            )?)
        };
        Ok(HistoryPage {
            source: HistorySource::Online,
            projection: page.projection_id.clone(),
            complete: page.complete,
            messages,
            activities: activities.ordered().into_iter().cloned().collect(),
            continuation,
        })
    }

    fn history_page_cache(
        &self,
        request: &HistoryPageRequest,
        max_messages: u32,
        max_bytes: u32,
    ) -> CoreResult<HistoryPage> {
        let (page, cursor) = self.read_full_cache_window(request, max_messages, max_bytes)?;
        // A watch persists a recent window independently of full history.
        // Make that window available offline without issuing a continuation
        // into older rows that the watch never synchronized.
        if cursor.is_none() {
            if let Some(recent) = self.cache()?.recent_history(&request.session)? {
                return self.cached_recent_page(request, &recent);
            }
        }
        Ok(page)
    }

    /// Read a cache snapshot with its consistent forward cut in a single
    /// lock acquisition. Recent-only coverage has a separate store.
    pub(crate) fn full_cache_window(
        &self,
        request: &HistoryPageRequest,
    ) -> CoreResult<(HistoryPage, Option<String>)> {
        let (count, bytes) = bounded(request.max_messages, request.max_bytes);
        self.read_full_cache_window(request, count, bytes)
    }

    fn read_full_cache_window(
        &self,
        request: &HistoryPageRequest,
        max_messages: u32,
        max_bytes: u32,
    ) -> CoreResult<(HistoryPage, Option<String>)> {
        let binding = match &request.continuation {
            Some(continuation) => Some(self.continuation_from_token(
                continuation,
                &request.session,
                HistoryMode::Cache,
            )?),
            None => None,
        };
        let cache = self.cache()?;
        let expected = binding
            .as_ref()
            .map(|binding| {
                let ordinal = binding
                    .next
                    .parse::<i64>()
                    .map_err(|_| snapshot_required("history continuation position is invalid"))?;
                if ordinal < 0 || binding.cut != "ordinal" || binding.source != HistorySource::Cache
                {
                    return Err(snapshot_required(
                        "history continuation position is invalid",
                    ));
                }
                Ok((
                    binding.projection.as_str(),
                    binding.generation,
                    binding.install.as_str(),
                    ordinal,
                ))
            })
            .transpose()?;
        let Some(window) =
            cache.bounded_history_window(&request.session, expected, max_messages, max_bytes)?
        else {
            if binding.is_some() {
                return Err(snapshot_required(
                    "cached history continuation is no longer available",
                ));
            }
            return Ok((
                HistoryPage {
                    source: HistorySource::Cache,
                    projection: String::new(),
                    complete: true,
                    messages: Vec::new(),
                    activities: Vec::new(),
                    continuation: None,
                },
                None,
            ));
        };
        if window.projection.is_empty() || window.projection.len() > 128 {
            return Err(snapshot_required(
                "cached history belongs to a previous content projection",
            ));
        }
        if window.older.is_some() && window.messages.is_empty() {
            return Err(CoreError::Api {
                code: Some(whalerein_proto::ErrorCode::PayloadTooLarge),
                message: "cached message exceeds the page budget".into(),
            });
        }
        let page_messages = window.messages;
        let mut activities = ToolActivities::default();
        activities.absorb(
            page_messages
                .iter()
                .flat_map(ConversationMessage::tool_activities),
        );
        let continuation = window
            .older
            .map(|older| {
                self.page_continuation(
                    &request.session,
                    &window.projection,
                    "ordinal",
                    &older.to_string(),
                    HistorySource::Cache,
                    window.generation,
                    &window.install,
                )
            })
            .transpose()?;
        Ok((
            HistoryPage {
                source: HistorySource::Cache,
                projection: window.projection,
                complete: continuation.is_none(),
                messages: page_messages,
                activities: activities.ordered().into_iter().cloned().collect(),
                continuation,
            },
            Some(window.cursor),
        ))
    }

    fn projection_reset(&self) -> CoreError {
        self.history_diagnostic("history_projection", "reset", "snapshot_required");
        snapshot_required("content projection changed; restart history")
    }

    /// Resolve one exact scoped committed message. It uses the same
    /// authorization, scope, identity and canonical decoding path as paging.
    pub async fn history_message(
        &self,
        reference: &MessageReference,
    ) -> CoreResult<ConversationMessage> {
        self.authorized_session(&reference.session)?;
        let max_messages = 1;
        let max_bytes = self.inline_history_byte_budget(&reference.session.host_id);
        let read = HistoryRead {
            session_id: reference.session.session_id.clone(),
            snapshot: false,
            after_cursor: String::new(),
            cut_cursor: String::new(),
            max_bytes,
            max_messages,
            page: None,
            exact: Some(reference.wire()),
            continuation: String::new(),
            source: HistorySource::Online.as_wire(),
        };
        let result = async {
            let response = self
                .query(
                    &reference.session.host_id,
                    RequestPayload {
                        payload: Some(request_payload::Payload::ReadHistory(read)),
                    },
                )
                .await?;
            let Some(response_payload::Payload::HistoryPage(page)) = response.payload else {
                return Err(CoreError::ProtocolIncompatible);
            };
            if page.session.as_ref() != Some(&whalerein_proto::SessionKey::from(&reference.session))
            {
                return Err(CoreError::Security("history scope mismatch".into()));
            }
            HistorySource::online_from_wire(page.source)?;
            if page.projection_id != reference.projection_id {
                return Err(self.projection_reset());
            }
            let batch = page
                .batch
                .as_ref()
                .ok_or_else(|| CoreError::Security("missing history batch".into()))?;
            validate_batch(batch)?;
            if batch.projection_id != reference.projection_id {
                return Err(self.projection_reset());
            }
            let mut matched = None;
            for change in &batch.changes {
                let message = change
                    .message
                    .as_ref()
                    .ok_or_else(|| CoreError::Security("missing history message".into()))?;
                validate_message(message)?;
                if message.message_id == reference.message_id {
                    if matched.is_some() {
                        return Err(CoreError::Security(
                            "history exact read returned duplicate messages".into(),
                        ));
                    }
                    matched = Some(message.clone().into());
                }
            }
            matched.ok_or_else(|| {
                CoreError::NotFound("committed message is no longer available".into())
            })
        }
        .await;
        match &result {
            Ok(_) => self.history_diagnostic("history_page", "succeeded", "none"),
            Err(error) => self.history_diagnostic("history_page", "failed", error.code()),
        }
        result
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "history/observation_tests.rs"]
mod observation_contract_tests;
