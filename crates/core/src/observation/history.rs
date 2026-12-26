//! Recent-window ownership for a paged conversation observation.
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use prost::Message;
use whalerein_proto::{
    request_payload, response_payload, HistoryBatch, HistoryPage as WirePage, HistoryRead,
    HistorySource, MessageUpsert, RequestPayload,
};

use crate::api::core::watch::UpdateSink;
use crate::api::{
    Core, CoreError, CoreResult, HistoryContinuity, HistorySnapshot, SessionEventPayload,
};
use crate::conversation::{Conversation, HistoryUnavailability};
use crate::history::{bounded, HistoryPage, HistoryPageRequest};
use crate::session::SessionKey;
use crate::sync::validate_batch;

use super::EventSink;

const REPAIR_PAGES: usize = 8;
const REPAIR_DEADLINE: Duration = Duration::from_secs(8);
const SEEN_POSITIONS: usize = 256;
const PENDING_BATCHES: usize = 256;
const REPAIR_MESSAGES: u32 = 100;

#[derive(Clone)]
struct Position {
    projection: String,
    cursor: String,
}

pub(super) type HistoryReadFuture =
    Pin<Box<dyn Future<Output = CoreResult<PreparedHistory>> + Send>>;

pub(super) struct PreparedHistory {
    repair: Option<Vec<HistoryBatch>>,
    baseline: Option<(HistoryPage, WirePage)>,
}

/// Decrypted history held while the baseline query is pending. Use the
/// existing control-stream byte budget and a separate batch count bound.
#[derive(Default)]
struct PendingHistory {
    batches: Vec<HistoryBatch>,
    bytes: usize,
}

impl PendingHistory {
    fn push(&mut self, batch: HistoryBatch, byte_budget: usize) -> CoreResult<bool> {
        validate_batch(&batch)?;
        let bytes = self.bytes.saturating_add(batch.encoded_len());
        if bytes > byte_budget || self.batches.len() >= PENDING_BATCHES {
            return Ok(false);
        }
        self.bytes = bytes;
        self.batches.push(batch);
        Ok(true)
    }
}

/// What unavailability code was last published to the client. Kept separate
/// from `snapshot_required` (which gates the next snapshot read) so a live
/// event that may have cleared the store's error re-arms one fresh report.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UnavailableReport {
    Clean,
    Reported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum LiveRecoveryState {
    Idle = 0,
    Seen = 1,
}

/// Typed cross-task recovery signal for live events that can clear a
/// transport-class history failure in the conversation store.
#[derive(Clone, Default)]
pub(super) struct LiveRecovery(Arc<AtomicU8>);

impl LiveRecovery {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn mark(&self) {
        self.0
            .store(LiveRecoveryState::Seen as u8, Ordering::SeqCst);
    }

    pub(super) fn take(&self) -> bool {
        self.0.swap(LiveRecoveryState::Idle as u8, Ordering::SeqCst)
            == LiveRecoveryState::Seen as u8
    }
}

/// The observation's forward position is independent of the reverse cut
/// returned in its history snapshot and the full synchronization cache.
pub(super) struct PagedHistory {
    request: HistoryPageRequest,
    position: Option<Position>,
    recent: Option<WirePage>,
    established: bool,
    invalidated: bool,
    /// Set when an unavailability report was published and cleared when a
    /// snapshot installs; it forces the next read to take a fresh baseline.
    snapshot_required: bool,
    /// Last unavailability code published to the client; same-code retries on
    /// one connection stay deduped until a live recovery signal arrives.
    unavailable_report: UnavailableReport,
    /// Set when a delivered live update could have recovered the store's
    /// history failure (attach State baseline, State update, committed
    /// message, Current Questions).
    live_recovery: LiveRecovery,
    pending: Option<PendingHistory>,
    seen: VecDeque<String>,
}

impl PagedHistory {
    pub(super) fn new(
        key: &SessionKey,
        (count, bytes): (u32, u32),
        live_recovery: LiveRecovery,
    ) -> Self {
        let mut request = HistoryPageRequest::new(key.clone());
        (request.max_messages, request.max_bytes) = bounded(count, bytes);
        Self {
            request,
            position: None,
            recent: None,
            established: false,
            invalidated: false,
            snapshot_required: false,
            unavailable_report: UnavailableReport::Clean,
            live_recovery,
            pending: None,
            seen: VecDeque::new(),
        }
    }

    /// Record that a live update which the store treats as recovery evidence
    /// was delivered. The next failed history read re-reports once even when
    /// it repeats the previous code.
    pub(super) fn mark_live_recovery(&self) {
        self.live_recovery.mark();
    }

    pub(super) async fn publish_cache(
        &mut self,
        core: &Core,
        conversation: &mut Conversation,
        sink: &mut EventSink<'_>,
    ) -> CoreResult<()> {
        let cache = core.cache()?;
        if let Some(recent) = cache.recent_history(&self.request.session)? {
            // When both records certify the same head, the complete view can
            // offer a local older continuation. Otherwise recent coverage has
            // its own cut and cannot be joined to an unrelated prefix.
            let same_full_head = cache
                .history_view(&self.request.session)?
                .is_some_and(|view| {
                    view.projection == recent.projection_id && view.cursor == recent.cut_cursor
                });
            if same_full_head {
                let (page, cursor) = core.full_cache_window(&self.request)?;
                if cursor.as_deref() == Some(recent.cut_cursor.as_str())
                    && page.projection == recent.projection_id
                {
                    self.position = Some(Position {
                        projection: page.projection.clone(),
                        cursor: recent.cut_cursor.clone(),
                    });
                    self.recent = Some(recent);
                    self.emit_cached_page(page, conversation, sink).await;
                    return Ok(());
                }
            }
            let page = core.cached_recent_page(&self.request, &recent)?;
            // An incomplete recent-only cache row with no visible content
            // cannot establish readiness. A certified full view may still
            // supply a usable cache baseline.
            if !page.messages.is_empty() || page.complete {
                self.position = Some(Position {
                    projection: recent.projection_id.clone(),
                    cursor: recent.cut_cursor.clone(),
                });
                self.recent = Some(recent);
                self.emit_cached_page(page, conversation, sink).await;
                return Ok(());
            }
        }
        let (page, cursor) = core.full_cache_window(&self.request)?;
        if let Some(cursor) = cursor {
            self.position = Some(Position {
                projection: page.projection.clone(),
                cursor,
            });
            self.emit_cached_page(page, conversation, sink).await;
        }
        Ok(())
    }

    async fn emit_cached_page(
        &self,
        page: HistoryPage,
        conversation: &mut Conversation,
        sink: &mut EventSink<'_>,
    ) {
        for row in &page.messages {
            conversation.mark_delivered_id(&row.message_id);
        }
        sink.publish(SessionEventPayload::HistorySnapshot(HistorySnapshot {
            page,
            continuity: HistoryContinuity::Replacement,
        }))
        .await;
    }

    pub(super) fn prepare(
        &mut self,
        core: &Core,
        projection: &str,
        head: &str,
    ) -> HistoryReadFuture {
        self.pending = Some(PendingHistory::default());
        let core = core.clone();
        let request = self.request.clone();
        let position = self
            .position
            .as_ref()
            .filter(|pos| !self.invalidated && pos.projection == projection)
            .cloned();
        let needs_snapshot = !self.established || self.snapshot_required;
        let projection = projection.to_owned();
        let head = head.to_owned();
        Box::pin(async move {
            // Collect a fixed-cut repair before delivering any part of it.
            // Partial repair cannot certify adjacency to the recent page.
            let repair = match position {
                Some(position) => {
                    core.repair_recent(&request.session, &position, &head)
                        .await?
                }
                None => None,
            };
            let baseline = if !needs_snapshot && repair.is_some() {
                None
            } else {
                Some(core.history_page_at(&request, &projection, &head).await?)
            };
            Ok(PreparedHistory { repair, baseline })
        })
    }

    pub(super) async fn install(
        &mut self,
        core: &Core,
        conversation: &mut Conversation,
        prepared: PreparedHistory,
        sink: &mut EventSink<'_>,
    ) -> CoreResult<()> {
        let PreparedHistory { repair, baseline } = prepared;
        let Some((page, recent)) = baseline else {
            self.snapshot_required = false;
            self.unavailable_report = UnavailableReport::Clean;
            return self
                .apply_repair(core, conversation, repair.expect("prepared repair"), sink)
                .await;
        };
        let replaced = repair.is_none();
        // A replacement is only silent for a cold baseline (cache or first
        // online read) or after a reset invalidated the earlier window. A
        // reconnect that already established a live baseline still owes the
        // viewer every unseen message identity: an unanchored recent window
        // must not swallow output merely because no overlap anchors it to the
        // old range. The established observation's WatchReady head is
        // authoritative, so an unanchored replacement is a forward window, not
        // an older history page.
        let trailing: Vec<MessageUpsert> = if replaced && self.established && !self.invalidated {
            let previous = self
                .recent
                .as_ref()
                .and_then(|page| page.batch.as_ref().map(|batch| (batch, page.complete)));
            let next = recent.batch.as_ref();
            match (previous, next) {
                (Some((previous, complete)), Some(next)) => {
                    overlapping_tail(previous, complete, next, |id| {
                        conversation.was_delivered(id)
                    })
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if let Some(repair) = repair {
            self.apply_repair(core, conversation, repair, sink).await?;
        }
        if replaced {
            conversation.clear_history_projection();
            self.seen.clear();
        }
        mark_unpublished_rows_delivered(conversation, &page.messages, &trailing);
        publish_changes(conversation, &trailing, sink).await?;
        self.position = Some(Position {
            projection: recent.projection_id.clone(),
            cursor: recent.cut_cursor.clone(),
        });
        self.recent = Some(recent);
        self.established = true;
        self.invalidated = false;
        self.snapshot_required = false;
        self.unavailable_report = UnavailableReport::Clean;
        self.persist(core);
        sink.publish(SessionEventPayload::HistorySnapshot(HistorySnapshot {
            page,
            continuity: if replaced {
                HistoryContinuity::Replacement
            } else {
                HistoryContinuity::Continuous
            },
        }))
        .await;
        Ok(())
    }

    pub(super) fn finish_read(&mut self) -> Vec<HistoryBatch> {
        std::mem::take(&mut self.pending)
            .map(|pending| pending.batches)
            .unwrap_or_default()
    }

    pub(super) fn invalidate(&mut self) {
        self.invalidated = true;
    }

    pub(super) async fn transport_unavailable(&mut self, code: &str, sink: &mut EventSink<'_>) {
        // Readable history survives a transport interruption. Connection
        // state reports the interruption while coverage is recovered.
        if !self.established {
            self.unavailable(code, sink).await;
        }
    }

    pub(super) async fn unavailable(&mut self, code: &str, sink: &mut EventSink<'_>) {
        // Consume the live-recovery signal on every failed read.
        //
        // A visible cached/online history baseline lets the store's live-event
        // recovery clear a retained (non-transport) history error, so a
        // repeated failure after that live event must be reported again. A
        // cache-only baseline sets `position` through `publish_cache` while
        // `established` remains false until the first online install; either
        // state means the store has a timeline to keep visible. Without any
        // baseline, a retained failure must stay deduped. Transport
        // unavailability always re-arms because the store clears it on live
        // events even before a baseline exists.
        let has_history_baseline = self.established || self.position.is_some();
        let transport = HistoryUnavailability::from_code(code) == HistoryUnavailability::Transport;
        if self.live_recovery.take() && (has_history_baseline || transport) {
            self.unavailable_report = UnavailableReport::Clean;
        }
        if !matches!(&self.unavailable_report, UnavailableReport::Reported(reported) if reported == code)
        {
            self.unavailable_report = UnavailableReport::Reported(code.into());
            self.snapshot_required = true;
            sink.publish(SessionEventPayload::HistoryUnavailable { code: code.into() })
                .await;
        }
    }

    /// Apply a validated contiguous batch. An unknown predecessor may be a
    /// pre-cut event queued during attach or a genuine gap. Forward repair
    /// against an authoritative cut handles both without comparing tokens.
    pub(super) async fn receive(
        &mut self,
        core: &Core,
        conversation: &mut Conversation,
        batch: HistoryBatch,
        byte_budget: usize,
        sink: &mut EventSink<'_>,
    ) -> CoreResult<bool> {
        if let Some(pending) = self.pending.as_mut() {
            return pending.push(batch, byte_budget);
        }
        validate_batch(&batch)?;
        if !self.established {
            return Ok(true);
        }
        let position = self.position.as_ref().expect("established paged history");
        if position.projection != batch.projection_id {
            return Ok(false);
        }
        if position.cursor == batch.to_cursor || self.seen.contains(&batch.to_cursor) {
            return Ok(true);
        }
        if position.cursor == batch.from_cursor {
            self.apply(core, conversation, batch, sink).await?;
            return Ok(true);
        }
        let Some(repair) = core
            .repair_recent(&self.request.session, position, "")
            .await?
        else {
            return Ok(false);
        };
        self.apply_repair(core, conversation, repair, sink).await?;
        Ok(true)
    }

    async fn apply_repair(
        &mut self,
        core: &Core,
        conversation: &mut Conversation,
        batches: Vec<HistoryBatch>,
        sink: &mut EventSink<'_>,
    ) -> CoreResult<()> {
        for batch in batches {
            self.apply(core, conversation, batch, sink).await?;
            if sink.failed {
                break;
            }
        }
        Ok(())
    }

    async fn apply(
        &mut self,
        core: &Core,
        conversation: &mut Conversation,
        batch: HistoryBatch,
        sink: &mut EventSink<'_>,
    ) -> CoreResult<()> {
        let position = self.position.as_mut().expect("validated prior position");
        self.seen.push_back(std::mem::replace(
            &mut position.cursor,
            batch.to_cursor.clone(),
        ));
        if self.seen.len() > SEEN_POSITIONS {
            self.seen.pop_front();
        }
        if let Some(recent) = self.recent.as_mut() {
            if fold_recent(
                recent,
                &batch,
                self.request.max_messages,
                self.request.max_bytes,
            ) {
                self.persist(core);
            }
        }
        let has_changes = !batch.changes.is_empty();
        publish_changes(conversation, &batch.changes, sink).await?;
        if has_changes {
            // A committed live message can clear a transport-class history
            // error in the store; a later identical failure must be reported
            // again.
            self.mark_live_recovery();
        }
        Ok(())
    }

    fn persist(&self, core: &Core) {
        if let Err(error) = core.cache().and_then(|cache| {
            cache
                .store_recent_history(
                    &self.request.session,
                    self.recent.as_ref().expect("recent range"),
                )
                .map_err(Into::into)
        }) {
            core.diagnostics
                .record_stage("core", "recent_history_cache", "failed", error.code());
        }
    }
}

/// Select the unseen tail of a same-projection replacement window.
///
/// When the replacement contains the old committed tail, the matching overlap
/// establishes both the order of that tail and where new output begins. When
/// no overlap anchors the windows (for example the Source refused forward
/// repair and the recent window moved past the old one), every change that this
/// viewer has not already delivered is still unseen output and must be
/// delivered once. The viewer's delivered identities, not an overlap guess,
/// decide what was already printed, so a previously delivered live commit that
/// escaped the old window cannot be replayed as new output. An empty prior
/// window only proves that when it was complete: an incomplete empty window
/// still falls back to the silent replacement it always used.
fn overlapping_tail(
    previous: &HistoryBatch,
    previous_complete: bool,
    next: &HistoryBatch,
    delivered: impl Fn(&str) -> bool,
) -> Vec<MessageUpsert> {
    if previous.projection_id != next.projection_id {
        return Vec::new();
    }
    let unseen = |changes: &[MessageUpsert]| -> Vec<MessageUpsert> {
        changes
            .iter()
            .filter(|change| !delivered(message_id(change)))
            .cloned()
            .collect()
    };
    let Some(anchor) = previous.changes.last().map(message_id) else {
        // An empty complete window has no tail to match and proves no earlier
        // authorized message preceded its cut; an incomplete empty window does
        // not, so it stays silent like a cold baseline.
        return if previous_complete {
            unseen(&next.changes)
        } else {
            Vec::new()
        };
    };
    let Some(end) = next
        .changes
        .iter()
        .position(|entry| message_id(entry) == anchor)
    else {
        // No anchor: the replacement moved past everything the previous window
        // held. Deliver each not-yet-delivered identity in page order.
        return unseen(&next.changes);
    };
    let overlap = previous.changes.len().min(end + 1);
    let earlier = &previous.changes[previous.changes.len() - overlap..];
    let current = &next.changes[end + 1 - overlap..=end];
    let tail = &next.changes[end + 1..];
    let previous_ids: HashSet<_> = previous.changes.iter().map(message_id).collect();
    if earlier
        .iter()
        .map(message_id)
        .eq(current.iter().map(message_id))
        && tail
            .iter()
            .all(|entry| !previous_ids.contains(message_id(entry)))
    {
        unseen(tail)
    } else {
        Vec::new()
    }
}

/// Mark every page row that is not about to be published as already visible.
///
/// The published tail is a filtered set, not necessarily a contiguous suffix
/// of the page: a delivered identity inside it is omitted. Selecting rows by
/// identity (rather than a prefix length) keeps an unseen row in the middle of
/// a filtered tail from being marked delivered before it is emitted.
fn mark_unpublished_rows_delivered(
    conversation: &mut Conversation,
    page: &[crate::conversation::ConversationMessage],
    trailing: &[MessageUpsert],
) {
    let published: HashSet<&str> = trailing.iter().map(message_id).collect();
    for row in page {
        if !published.contains(row.message_id.as_str()) {
            conversation.mark_delivered_id(&row.message_id);
        }
    }
}

async fn publish_changes(
    conversation: &mut Conversation,
    changes: &[MessageUpsert],
    sink: &mut EventSink<'_>,
) -> CoreResult<()> {
    for change in changes {
        if let Some(update) = conversation.committed_once(change)? {
            if !sink.emit(&update).await {
                return Ok(());
            }
        }
        for activity in conversation.take_activity_updates() {
            if !sink.emit(&activity).await {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn fold_recent(recent: &mut WirePage, incoming: &HistoryBatch, count: u32, budget: u32) -> bool {
    let batch = recent.batch.as_mut().expect("validated recent range");
    let contiguous = recent.cut_cursor == incoming.from_cursor;
    let mut candidate = if contiguous {
        batch.changes.clone()
    } else {
        Vec::new()
    };
    for change in &incoming.changes {
        let id = message_id(change);
        if let Some(index) = candidate
            .iter()
            .position(|existing| message_id(existing) == id)
        {
            candidate[index] = change.clone();
        } else {
            candidate.push(change.clone());
        }
    }
    let mut bytes = 0;
    let keep = candidate
        .iter()
        .rev()
        .take(count as usize)
        .take_while(|change| {
            bytes += change.encoded_len();
            bytes <= budget as usize
        })
        .count();
    // Never replace a persisted recent window with an empty incomplete suffix
    // when the newest commit alone exceeds the window budget, and never
    // advance the cursor over an unretained gap without a readable suffix.
    if (!candidate.is_empty() && keep == 0) || (!contiguous && keep == 0) {
        return false;
    }
    if keep < candidate.len() || !contiguous {
        candidate.drain(..candidate.len() - keep);
        recent.complete = false;
        // The retained suffix is now shorter than its original reverse page.
        // Its updated lower bound is internal and never used with a Source.
        batch.from_cursor = format!("retained:{}", message_id(&candidate[0]));
    }
    batch.changes = candidate;
    batch.to_cursor = incoming.to_cursor.clone();
    recent.cut_cursor = incoming.to_cursor.clone();
    recent.continuation.clear();
    true
}

fn message_id(change: &MessageUpsert) -> &str {
    &change
        .message
        .as_ref()
        .expect("validated history message")
        .message_id
}

impl Core {
    async fn repair_recent(
        &self,
        key: &SessionKey,
        position: &Position,
        cut: &str,
    ) -> CoreResult<Option<Vec<HistoryBatch>>> {
        if position.cursor == cut {
            return Ok(Some(Vec::new()));
        }
        match tokio::time::timeout(
            REPAIR_DEADLINE,
            self.repair_recent_range(key, position, cut),
        )
        .await
        {
            Ok(Ok(repair)) => Ok(repair),
            Ok(Err(error)) if !super::watch_fatal(&error) => Ok(None),
            Ok(Err(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    async fn repair_recent_range(
        &self,
        key: &SessionKey,
        position: &Position,
        cut: &str,
    ) -> CoreResult<Option<Vec<HistoryBatch>>> {
        let page_bytes = self.inline_history_byte_budget(&key.host_id);
        let mut batches = Vec::new();
        let mut after = position.cursor.clone();
        let mut cut = cut.to_owned();
        let mut seen = HashSet::from([after.clone()]);
        let mut bytes = 0;
        for _ in 0..REPAIR_PAGES {
            let response = self
                .query(
                    &key.host_id,
                    RequestPayload {
                        payload: Some(request_payload::Payload::ReadHistory(HistoryRead {
                            session_id: key.session_id.clone(),
                            snapshot: false,
                            after_cursor: after.clone(),
                            cut_cursor: cut.clone(),
                            max_bytes: page_bytes,
                            max_messages: REPAIR_MESSAGES,
                            source: HistorySource::Online as i32,
                            ..Default::default()
                        })),
                    },
                )
                .await?;
            let Some(response_payload::Payload::HistoryPage(page)) = response.payload else {
                // A repair read expects a `HistoryPage`; another payload
                // variant is a peer shape mismatch and terminates the
                // observation with the upgrade contract instead of retrying
                // as a transient security failure.
                return Err(CoreError::ProtocolIncompatible);
            };
            let Some(batch) = page.batch else {
                return Err(CoreError::Security(
                    "missing history repair interval".into(),
                ));
            };
            if page.session.as_ref() != Some(&whalerein_proto::SessionKey::from(key))
                || page.snapshot
                || page.source != HistorySource::Online as i32
            {
                return Err(CoreError::Security("history repair scope mismatch".into()));
            }
            if page.projection_id != position.projection
                || batch.projection_id != position.projection
                || batch.from_cursor != after
                || page.cut_cursor.is_empty()
                || (!cut.is_empty() && page.cut_cursor != cut)
                || (page.complete && page.cut_cursor != batch.to_cursor)
            {
                return Ok(None);
            }
            validate_batch(&batch)?;
            bytes += batch.encoded_len();
            if bytes > REPAIR_PAGES * page_bytes as usize
                || batch.changes.len() > REPAIR_MESSAGES as usize
            {
                return Ok(None);
            }
            cut = page.cut_cursor;
            after.clone_from(&batch.to_cursor);
            if after != batch.from_cursor {
                if !seen.insert(after.clone()) {
                    return Ok(None);
                }
                batches.push(batch);
            } else if !page.complete {
                return Ok(None);
            }
            if page.complete {
                return Ok(Some(batches));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::test_support::history_message;

    fn upsert(id: &str, text: &str) -> MessageUpsert {
        MessageUpsert {
            message: Some(history_message(id, text)),
            origin: None,
        }
    }

    fn recent_page(cut: &str, complete: bool, changes: Vec<MessageUpsert>) -> WirePage {
        WirePage {
            projection_id: "projection-1".into(),
            cut_cursor: cut.into(),
            complete,
            batch: Some(HistoryBatch {
                from_cursor: "c0".into(),
                to_cursor: cut.into(),
                batch_id: "b0".into(),
                projection_id: "projection-1".into(),
                changes,
            }),
            ..Default::default()
        }
    }

    fn incoming_batch(from: &str, to: &str, changes: Vec<MessageUpsert>) -> HistoryBatch {
        HistoryBatch {
            from_cursor: from.into(),
            to_cursor: to.into(),
            batch_id: format!("batch-{to}"),
            projection_id: "projection-1".into(),
            changes,
        }
    }

    fn ids(page: &WirePage) -> Vec<&str> {
        page.batch
            .as_ref()
            .unwrap()
            .changes
            .iter()
            .map(message_id)
            .collect()
    }

    #[test]
    fn fold_recent_preserves_window_on_oversized_commit_and_recovers_without_gap() {
        let mut recent = recent_page("c2", true, vec![upsert("m1", "a"), upsert("m2", "b")]);

        // Oversized commit alone exceeds the 256-byte budget: preserve [m1, m2] at c2.
        let oversized = incoming_batch("c2", "c3", vec![upsert("m3", &"x".repeat(512))]);
        assert!(!fold_recent(&mut recent, &oversized, 10, 256));
        assert_eq!(ids(&recent), ["m1", "m2"]);
        assert_eq!(recent.cut_cursor, "c2");
        assert!(recent.complete);

        // Non-contiguous empty batch must not advance cut_cursor past the skipped commit.
        let empty_after_gap = incoming_batch("c3", "c4", Vec::new());
        assert!(!fold_recent(&mut recent, &empty_after_gap, 10, 256));
        assert_eq!(ids(&recent), ["m1", "m2"]);
        assert_eq!(recent.cut_cursor, "c2");

        // Subsequent small commit replaces with a fresh contiguous suffix [m4] and marks incomplete.
        let small = incoming_batch("c4", "c5", vec![upsert("m4", "ok")]);
        assert!(fold_recent(&mut recent, &small, 10, 256));
        assert_eq!(ids(&recent), ["m4"]);
        assert_eq!(recent.cut_cursor, "c5");
        assert_eq!(recent.batch.as_ref().unwrap().from_cursor, "retained:m4");
        assert!(!recent.complete);
    }

    #[test]
    fn fold_recent_handles_oversized_first_commit_on_empty_session() {
        let mut recent = recent_page("c0", true, Vec::new());
        let oversized = incoming_batch("c0", "c1", vec![upsert("m1", &"x".repeat(512))]);
        assert!(!fold_recent(&mut recent, &oversized, 10, 256));
        assert!(ids(&recent).is_empty());
        assert_eq!(recent.cut_cursor, "c0");
        assert!(recent.complete);

        let small = incoming_batch("c1", "c2", vec![upsert("m2", "ok")]);
        assert!(fold_recent(&mut recent, &small, 10, 256));
        assert_eq!(ids(&recent), ["m2"]);
        assert_eq!(recent.cut_cursor, "c2");
        assert!(!recent.complete);
    }

    fn tail_ids(changes: &[MessageUpsert]) -> Vec<&str> {
        changes.iter().map(message_id).collect()
    }

    #[test]
    fn a_disjoint_replacement_delivers_every_unseen_message() {
        let previous = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        let next = incoming_batch("c4", "c6", vec![upsert("m5", "e"), upsert("m6", "f")]);
        let delivered = |id: &str| matches!(id, "m1" | "m2");
        let tail = overlapping_tail(&previous, true, &next, delivered);
        assert_eq!(tail_ids(&tail), ["m5", "m6"]);
    }

    #[test]
    fn an_overlapping_tail_never_replays_an_already_delivered_commit() {
        let previous = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        // m3 was delivered live but did not enter the previous recent window
        // (for example after a fold was refused); it must not print twice.
        let next = incoming_batch(
            "c2",
            "c4",
            vec![upsert("m2", "b"), upsert("m3", "c"), upsert("m4", "d")],
        );
        let delivered = |id: &str| matches!(id, "m1" | "m2" | "m3");
        let tail = overlapping_tail(&previous, true, &next, delivered);
        assert_eq!(tail_ids(&tail), ["m4"]);
    }

    #[test]
    fn an_empty_previous_window_delivers_only_unseen_messages() {
        let previous = incoming_batch("c0", "c0", Vec::new());
        let next = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        let delivered = |id: &str| id == "m1";
        let tail = overlapping_tail(&previous, true, &next, delivered);
        assert_eq!(tail_ids(&tail), ["m2"]);
    }

    #[test]
    fn an_incomplete_empty_previous_window_stays_silent() {
        let previous = incoming_batch("c0", "c0", Vec::new());
        let next = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        let tail = overlapping_tail(&previous, false, &next, |_| false);
        assert!(
            tail.is_empty(),
            "an incomplete empty window cannot certify an older history page as new"
        );
    }

    #[test]
    fn a_filtered_tail_keeps_an_unseen_middle_row_publishable() {
        let previous = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        let next = incoming_batch(
            "c2",
            "c4",
            vec![upsert("m2", "b"), upsert("m3", "c"), upsert("m4", "d")],
        );
        // m4 was delivered out of band; m3 was not. The filtered tail is [m3],
        // not a suffix of the page, and install must still publish it.
        let delivered = |id: &str| matches!(id, "m1" | "m2" | "m4");
        let tail = overlapping_tail(&previous, true, &next, delivered);
        assert_eq!(tail_ids(&tail), ["m3"]);

        let mut conversation = Conversation::default();
        for id in ["m1", "m2", "m4"] {
            conversation.mark_delivered_id(id);
        }
        let rows: Vec<_> = ["m1", "m2", "m3", "m4"]
            .iter()
            .map(|id| crate::api::test_support::history_message(id, "x").into())
            .collect();
        mark_unpublished_rows_delivered(&mut conversation, &rows, &tail);
        assert!(conversation.was_delivered("m2"));
        assert!(conversation.was_delivered("m4"));
        assert!(
            !conversation.was_delivered("m3"),
            "an unseen row between delivered rows must remain publishable"
        );
        assert!(
            conversation.committed_once(&tail[0]).unwrap().is_some(),
            "the unseen middle row must still reach the viewer"
        );
    }

    #[test]
    fn a_replacement_in_another_projection_is_never_new_output() {
        let previous = incoming_batch("c0", "c2", vec![upsert("m1", "a"), upsert("m2", "b")]);
        let mut next = incoming_batch("c2", "c4", vec![upsert("m3", "c"), upsert("m4", "d")]);
        next.projection_id = "projection-2".into();
        let tail = overlapping_tail(&previous, true, &next, |_| false);
        assert!(tail.is_empty(), "a projection reset must stay silent");
    }
}
