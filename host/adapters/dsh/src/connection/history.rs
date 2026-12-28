use std::collections::HashSet;

use serde_json::{json, Value};
use whalerein_hub::{
    AdapterError, HistoryBlock, HistoryCursor, HistoryMessage, HistoryPage, NativeSessionId,
    ToolActivity, ToolOutcome, ToolResultPart,
};

use super::{history_cursor, DshConnection};
use crate::events::{is_retry_lifecycle_event, Projection};
use crate::protocol::{HistoryResult, WireSessionEvent};

const PROJECTED_CURSOR_PREFIX: &str = "dsh-projected:";
const RETRY_SEED_PAGE_LIMIT: usize = 200;
const RAW_BATCH_LIMIT: usize = 200;
const MAX_RAW_BATCHES: usize = 6;
/// A reverse page must begin on a turn boundary: a page that starts inside an
/// assistant turn would return that turn as a partial message, and the older
/// page would re-project the remaining segment under a different message id.
/// Reaching the boundary can need far more raw batches than a normal page, so
/// the chase has its own wider bound; a turn that cannot be completed inside it
/// fails explicitly (`payload_too_large`) instead of leaking a splittable turn.
const MAX_TURN_BATCHES: usize = 64;
/// Byte ceiling for the raw-event buffer assembled while chasing a turn
/// boundary so one oversized assistant turn cannot grow memory unboundedly
/// before failing with `ResponseTooLarge`.
const MAX_TURN_CHASE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
struct AggregatedMessage {
    first_seq: i64,
    last_seq: i64,
    message: HistoryMessage,
}

#[derive(Debug, Clone, Copy)]
struct ProjectedCursor {
    head: i64,
    before: i64,
    emitted: usize,
}

impl ProjectedCursor {
    fn decode(cursor: &str) -> Result<Option<Self>, AdapterError> {
        let Some(cursor) = cursor.strip_prefix(PROJECTED_CURSOR_PREFIX) else {
            return Ok(None);
        };
        let parsed = (|| {
            let (head, suffix) = cursor.split_once(':')?;
            let (before, emitted) = suffix.split_once(':')?;
            let (head, before, emitted) = (
                head.parse::<i64>().ok()?,
                before.parse().ok()?,
                emitted.parse().ok()?,
            );
            (head >= 0 && before > 0 && before <= head.saturating_add(1)).then_some(Self {
                head,
                before,
                emitted,
            })
        })();
        parsed
            .map(Some)
            .ok_or_else(|| AdapterError::Protocol("invalid projected DSH history cursor".into()))
    }

    fn encode(self) -> HistoryCursor {
        HistoryCursor(format!(
            "{PROJECTED_CURSOR_PREFIX}{}:{}:{}",
            self.head, self.before, self.emitted
        ))
    }

    fn remove_replayed(&self, messages: &mut Vec<AggregatedMessage>) -> Result<(), AdapterError> {
        if self.emitted == 0 {
            return Ok(());
        }
        let available = messages
            .iter()
            .rev()
            .take_while(|entry| entry.last_seq == self.before - 1)
            .count();
        if available < self.emitted {
            return Err(AdapterError::Protocol(
                "projected DSH history boundary changed".into(),
            ));
        }
        messages.truncate(messages.len() - self.emitted);
        Ok(())
    }
}

struct OpenAssistantTurn {
    first_seq: i64,
    last_seq: i64,
    authored_at_unix_ms: i64,
    last_assistant_id: Option<String>,
    blocks: Vec<HistoryBlock>,
    text_parts: Vec<String>,
}

impl OpenAssistantTurn {
    fn new(seq: i64, authored_at_unix_ms: i64) -> Self {
        Self {
            first_seq: seq,
            last_seq: seq,
            authored_at_unix_ms,
            last_assistant_id: None,
            blocks: Vec::new(),
            text_parts: Vec::new(),
        }
    }

    fn finish(self) -> AggregatedMessage {
        let message_id = self
            .last_assistant_id
            .unwrap_or_else(|| format!("turn-{}", self.first_seq));
        AggregatedMessage {
            first_seq: self.first_seq,
            last_seq: self.last_seq,
            message: HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: self.authored_at_unix_ms,
                message_id,
                role: "assistant".into(),
                blocks: self.blocks,
                text: self.text_parts.join("\n\n"),
            },
        }
    }
}

fn merge_tool_activity(blocks: &mut Vec<HistoryBlock>, incoming: ToolActivity) {
    if !incoming.call_id.is_empty() {
        if let Some(HistoryBlock::ToolActivity(existing)) = blocks.iter_mut().find(|block| {
            matches!(block, HistoryBlock::ToolActivity(tool) if tool.call_id == incoming.call_id)
        }) {
            if (existing.name.is_empty() || existing.name == "Tool")
                && !incoming.name.is_empty()
                && incoming.name != "Tool"
            {
                existing.name = incoming.name;
            }
            if existing.summary.is_none() && incoming.summary.is_some() {
                existing.summary = incoming.summary;
            }
            if incoming.progress.is_some() {
                existing.progress = incoming.progress;
            }
            for stage in incoming.stages {
                if !existing.stages.contains(&stage) {
                    existing.stages.push(stage);
                }
            }
            if !incoming.result.is_empty() {
                existing.result = incoming.result;
            }
            if incoming.outcome != ToolOutcome::Unspecified {
                existing.outcome = incoming.outcome;
            }
            if incoming.failure_code.is_some() {
                existing.failure_code = incoming.failure_code;
            }
            if !incoming.questions.is_empty() {
                existing.questions = incoming.questions;
            }
            return;
        }
    }
    blocks.push(HistoryBlock::ToolActivity(incoming));
}

/// Fold raw DSH events into logical turn-level `HistoryMessage`s so each
/// assistant turn (reasoning + tool calls/results + reply text) counts as one
/// message for pagination while keeping `user` and `notice` entries distinct.
fn aggregate_turns(
    events: &[WireSessionEvent],
    projection: &mut Projection,
) -> Vec<AggregatedMessage> {
    let mut out = Vec::new();
    let mut open_turn: Option<OpenAssistantTurn> = None;

    for event in events {
        if event.kind == "turn/start" {
            if let Some(turn) = open_turn.take() {
                out.push(turn.finish());
            }
        }
        for msg in projection.messages(event) {
            match msg.role.as_str() {
                "assistant" => {
                    let turn = open_turn.get_or_insert_with(|| {
                        OpenAssistantTurn::new(event.seq, msg.authored_at_unix_ms)
                    });
                    turn.last_seq = event.seq;
                    turn.authored_at_unix_ms =
                        turn.authored_at_unix_ms.max(msg.authored_at_unix_ms);
                    turn.last_assistant_id = Some(msg.message_id);
                    if !msg.text.trim().is_empty() {
                        turn.text_parts.push(msg.text);
                    }
                    for block in msg.blocks {
                        match block {
                            HistoryBlock::ToolActivity(activity) => {
                                merge_tool_activity(&mut turn.blocks, activity);
                            }
                            other => turn.blocks.push(other),
                        }
                    }
                }
                "tool" => {
                    let turn = open_turn.get_or_insert_with(|| {
                        OpenAssistantTurn::new(event.seq, msg.authored_at_unix_ms)
                    });
                    turn.last_seq = event.seq;
                    turn.authored_at_unix_ms =
                        turn.authored_at_unix_ms.max(msg.authored_at_unix_ms);
                    for block in msg.blocks {
                        match block {
                            HistoryBlock::ToolActivity(activity) => {
                                merge_tool_activity(&mut turn.blocks, activity);
                            }
                            other => turn.blocks.push(other),
                        }
                    }
                }
                _ => {
                    if let Some(turn) = open_turn.take() {
                        out.push(turn.finish());
                    }
                    out.push(AggregatedMessage {
                        first_seq: event.seq,
                        last_seq: event.seq,
                        message: msg,
                    });
                }
            }
        }
        if event.kind == "turn/end" {
            if let Some(turn) = open_turn.take() {
                out.push(turn.finish());
            }
        }
    }

    if let Some(turn) = open_turn.take() {
        out.push(turn.finish());
    }
    out
}

fn byte_budget_for(max_bytes: usize) -> usize {
    if max_bytes > 0 {
        (max_bytes * 4 / 5).max(4 * 1024)
    } else {
        usize::MAX
    }
}

/// True when `events` begins on a clean turn boundary so the oldest aggregated
/// assistant turn in `events` is not missing earlier tool calls from an older
/// raw batch. Internal context injections (`user/message` with
/// `source.kind != "user"`) can occur mid-turn and are not turn boundaries.
fn starts_on_turn_boundary(events: &[WireSessionEvent]) -> bool {
    let Some(first) = events.first() else {
        return true;
    };
    first.kind == "turn/start"
        || (first.kind == "user/message"
            && first
                .data
                .get("source")
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                == Some("user"))
}

/// Rough encoded-byte estimate for one projected history message so
/// `retain_newest` can stop from the oldest end before exceeding `max_bytes`.
fn estimated_message_bytes(message: &HistoryMessage) -> usize {
    let mut bytes = 128 + message.message_id.len() + message.role.len() + message.text.len();
    for block in &message.blocks {
        bytes += 64;
        match block {
            HistoryBlock::Text { text } | HistoryBlock::Reasoning { text } => bytes += text.len(),
            HistoryBlock::ToolActivity(activity) => {
                bytes += activity.call_id.len()
                    + activity.name.len()
                    + activity.summary.as_deref().map_or(0, str::len)
                    + activity.progress.as_deref().map_or(0, str::len)
                    + activity.failure_code.as_deref().map_or(0, str::len);
                for part in &activity.result {
                    if let ToolResultPart::Text { text } = part {
                        bytes += text.len() + 32;
                    }
                }
            }
            HistoryBlock::Notice(notice) => {
                bytes += notice.summary.as_deref().map_or(0, str::len);
            }
            HistoryBlock::Attachment(att) => {
                bytes += att.name.len() + att.media_type.len() + 64;
            }
        }
    }
    bytes
}

/// Budget the aggregated page strictly within both `limit` (the Core security
/// bound `messages.len() <= max_messages`) and `max_bytes`, trimming only from
/// the oldest end so newest messages are never dropped.
fn retain_newest(
    messages: &mut Vec<AggregatedMessage>,
    limit: usize,
    max_bytes: usize,
    head: i64,
    previous: Option<ProjectedCursor>,
) -> Option<HistoryCursor> {
    if messages.is_empty() {
        return None;
    }
    let byte_budget = byte_budget_for(max_bytes);
    let mut retained = 0usize;
    let mut total_bytes = 0usize;
    let mut start = messages.len();
    while start > 0 && retained < limit {
        let next_bytes = estimated_message_bytes(&messages[start - 1].message);
        if retained > 0 && total_bytes.saturating_add(next_bytes) > byte_budget {
            break;
        }
        start -= 1;
        retained += 1;
        total_bytes = total_bytes.saturating_add(next_bytes);
    }
    if start == 0 {
        return None;
    }
    let first_retained = messages[start].first_seq;
    let split_event = messages[start - 1].last_seq == first_retained;
    let boundary = if split_event {
        let retained_at_boundary = messages[start..]
            .iter()
            .take_while(|entry| entry.first_seq == first_retained)
            .count();
        let before = first_retained + 1;
        let previous = previous
            .filter(|cursor| cursor.before == before)
            .map_or(0, |cursor| cursor.emitted);
        ProjectedCursor {
            head,
            before,
            emitted: previous + retained_at_boundary,
        }
    } else {
        ProjectedCursor {
            head,
            before: first_retained,
            emitted: 0,
        }
    };
    messages.drain(..start);
    Some(boundary.encode())
}

/// Return turns whose `step/end` or `turn/end` in `events` is not preceded by a
/// turn boundary (`turn/start` or earlier `turn/end`) within the same page.
fn unresolved_retry_turns(events: &[WireSessionEvent]) -> HashSet<Option<u64>> {
    let mut closed = HashSet::new();
    let mut needed = HashSet::new();
    for event in events {
        match event.kind.as_str() {
            "turn/start" => {
                if let Some(turn) = event.data.get("turn").and_then(Value::as_u64) {
                    closed.insert(Some(turn));
                }
            }
            "step/end" | "turn/end" => {
                let turn = event.data.get("turn").and_then(Value::as_u64);
                if !closed.contains(&turn) {
                    needed.insert(turn);
                }
                if event.kind == "turn/end" {
                    closed.insert(turn);
                }
            }
            _ => {}
        }
    }
    needed
}

impl DshConnection {
    async fn seed_projection(
        &self,
        session: &NativeSessionId,
        page: &HistoryResult,
        reverse: bool,
        after_seq: Option<i64>,
    ) -> Result<Projection, AdapterError> {
        let mut needed = unresolved_retry_turns(&page.events);
        if needed.is_empty() {
            return Ok(Projection::default());
        }
        let Some(first_seq) = page.events.first().map(|event| event.seq) else {
            return Ok(Projection::default());
        };
        let mut next_cursor: Option<String>;
        let mut initial_through: Option<i64> = None;
        if reverse {
            if !page.has_more {
                return Ok(Projection::default());
            }
            next_cursor = page.next_cursor.clone();
        } else {
            if after_seq.is_none_or(|seq| seq < 0) || first_seq <= 0 {
                return Ok(Projection::default());
            }
            next_cursor = None;
            initial_through = Some(first_seq - 1);
        }

        let mut prior_rev = Vec::new();
        let mut oldest_seen = first_seq;
        while !needed.is_empty() {
            let mut params = json!({"session_id": session.0, "limit": RETRY_SEED_PAGE_LIMIT});
            if let Some(cursor) = next_cursor.take() {
                params["cursor"] = Value::String(cursor);
            } else if let Some(through) = initial_through.take() {
                params["through_seq"] = json!(through);
            } else {
                break;
            }
            let older: HistoryResult = self.call("session.history", params).await?;
            for event in older
                .events
                .iter()
                .rev()
                .filter(|event| event.seq < oldest_seen)
            {
                if is_retry_lifecycle_event(event) {
                    prior_rev.push(event.clone());
                }
                match event.kind.as_str() {
                    "turn/end" => {
                        needed.remove(&event.data.get("turn").and_then(Value::as_u64));
                    }
                    "turn/start" => {
                        if let Some(turn) = event.data.get("turn").and_then(Value::as_u64) {
                            needed.remove(&Some(turn));
                        }
                    }
                    _ => {}
                }
                if needed.is_empty() {
                    break;
                }
            }
            if needed.is_empty() || !older.has_more {
                break;
            }
            let page_oldest = older
                .events
                .first()
                .map(|event| event.seq)
                .filter(|&seq| seq < oldest_seen)
                .ok_or_else(|| AdapterError::Protocol("DSH history did not advance".into()))?;
            oldest_seen = page_oldest;
            next_cursor = Some(older.next_cursor.ok_or_else(|| {
                AdapterError::Protocol("DSH history did not provide a continuation".into())
            })?);
        }

        let mut projection = Projection::default();
        for event in prior_rev.iter().rev() {
            projection.observe(event);
        }
        Ok(projection)
    }

    pub(super) async fn history_at(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        let limit = limit.clamp(1, 500);
        let projection_windows = self.hello.supports("session.history_before_seq");
        let mut params = json!({"session_id": session.0});
        let cut = cut
            .filter(|cut| !matches!(cut.0.as_str(), "history-start" | "history-end"))
            .map(|cut| sequence(&cut.0, "invalid DSH history cut"))
            .transpose()?;
        let projected = cursor
            .as_ref()
            .map(|cursor| ProjectedCursor::decode(&cursor.0))
            .transpose()?
            .flatten();
        if let Some(boundary) = projected {
            if !projection_windows || cut.is_some_and(|cut| cut != boundary.head) {
                return Err(AdapterError::Protocol(
                    "projected DSH history cut changed".into(),
                ));
            }
            params["through_seq"] = json!(boundary.head);
            params["before_seq"] = json!(boundary.before);
        } else {
            if let Some(cut) = cut {
                params["through_seq"] = json!(cut);
            }
            if let Some(cursor) = cursor {
                select_position(
                    &mut params,
                    &cursor.0,
                    self.hello.supports("session.history_forward"),
                )?;
            }
        }
        let after_seq = params.get("after_seq").and_then(Value::as_i64);
        let reverse = after_seq.is_none();
        let raw_limit = if reverse && projection_windows {
            // Widen the native batch up to the raw-batch bound, but never
            // below the caller's accepted limit. `clamp(limit, RAW_BATCH_LIMIT)`
            // panics once `limit > RAW_BATCH_LIMIT`.
            limit.saturating_mul(4).min(RAW_BATCH_LIMIT.max(limit))
        } else {
            limit
        };
        params["limit"] = json!(raw_limit);
        let mut result: HistoryResult = self.call("session.history", params).await?;
        if projected.is_some_and(|cursor| result.head_seq != Some(cursor.head)) {
            return Err(AdapterError::Protocol(
                "projected DSH history cut changed".into(),
            ));
        }
        if result.has_more && result.next_cursor.is_none() {
            return Err(AdapterError::Protocol(
                "DSH history did not provide a continuation".into(),
            ));
        }
        if reverse && projection_windows {
            let byte_budget = byte_budget_for(max_bytes);
            let mut batches = 1usize;
            loop {
                if !result.has_more {
                    break;
                }
                let mut probe = Projection::default();
                let aggregated = aggregate_turns(&result.events, &mut probe);
                let total_bytes: usize = aggregated
                    .iter()
                    .map(|entry| estimated_message_bytes(&entry.message))
                    .sum();
                let enough_messages = aggregated.len() >= limit || total_bytes >= byte_budget;
                if starts_on_turn_boundary(&result.events) {
                    // Keep gathering older raw batches only while the page is
                    // short and the normal batch budget is not exhausted.
                    if enough_messages || batches >= MAX_RAW_BATCHES {
                        break;
                    }
                } else if batches >= MAX_TURN_BATCHES || total_bytes >= MAX_TURN_CHASE_BYTES {
                    // The page would start inside an assistant turn or exceed
                    // the turn-chase memory budget. Emitting a partial turn
                    // would let the older page re-project another segment of
                    // the same native turn under a new message id, so fail
                    // explicitly (`payload_too_large`).
                    return Err(AdapterError::ResponseTooLarge);
                }
                let Some(next_cursor) = result.next_cursor.clone() else {
                    break;
                };
                let oldest_seen = result.events.first().map(|event| event.seq);
                let mut older_params = json!({
                    "session_id": session.0,
                    "limit": raw_limit,
                    "cursor": next_cursor,
                });
                if let Some(head) = result.head_seq {
                    older_params["through_seq"] = json!(head);
                }
                let older: HistoryResult = self.call("session.history", older_params).await?;
                if older.has_more && older.next_cursor.is_none() {
                    return Err(AdapterError::Protocol(
                        "DSH history did not provide a continuation".into(),
                    ));
                }
                let mut prefix: Vec<WireSessionEvent> = older
                    .events
                    .into_iter()
                    .filter(|event| oldest_seen.is_none_or(|oldest| event.seq < oldest))
                    .collect();
                if prefix.is_empty() {
                    result.has_more = older.has_more;
                    result.next_cursor = older.next_cursor;
                    break;
                }
                prefix.extend(result.events);
                result.events = prefix;
                result.has_more = older.has_more;
                result.next_cursor = older.next_cursor;
                batches += 1;
            }
            // A read that stopped exactly at the end of the native history may
            // begin inside a turn whose start was never retained; there is no
            // older page that could re-project it, so keep that terminal page.
            // Any other mid-turn start would split the turn across pages.
            if result.has_more && !starts_on_turn_boundary(&result.events) {
                return Err(AdapterError::ResponseTooLarge);
            }
        }
        let mut projection = self
            .seed_projection(session, &result, reverse, after_seq)
            .await?;
        let mut messages = aggregate_turns(&result.events, &mut projection);
        if let Some(boundary) = projected {
            boundary.remove_replayed(&mut messages)?;
        }
        let mut next_cursor = result.next_cursor.map(HistoryCursor);
        let mut complete = !result.has_more;
        if projection_windows && reverse && (messages.len() > limit || max_bytes > 0) {
            let head = result
                .head_seq
                .ok_or_else(|| AdapterError::Protocol("DSH history cut is missing".into()))?;
            if let Some(trimmed_cursor) =
                retain_newest(&mut messages, limit, max_bytes, head, projected)
            {
                next_cursor = Some(trimmed_cursor);
                complete = false;
            }
        }
        // A source without the projected-window capability cannot hand out a
        // continuation cursor for a trimmed page, and silently dropping rows
        // would break cursor continuity. Turning one native event into several
        // projected messages (a `step/end` cancelling retries seeded from an
        // older page) can therefore exceed the caller's message bound. Writing
        // an over-bound page would violate the ReadHistory contract Core
        // enforces, so fail explicitly instead of returning it.
        if messages.len() > limit {
            return Err(AdapterError::ResponseTooLarge);
        }
        Ok(HistoryPage {
            head_cursor: result.head_seq.map(history_cursor),
            messages: messages.into_iter().map(|entry| entry.message).collect(),
            next_cursor,
            complete,
        })
    }
}

fn sequence(cursor: &str, error: &'static str) -> Result<i64, AdapterError> {
    cursor
        .strip_prefix("seq:")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| AdapterError::Protocol(error.into()))
}

fn select_position(params: &mut Value, cursor: &str, forward: bool) -> Result<(), AdapterError> {
    match cursor {
        "history-start" if forward => params["after_seq"] = json!(-1),
        "history-start" | "history-end" => {}
        cursor if forward && cursor.starts_with("seq:") => {
            params["after_seq"] = json!(sequence(cursor, "invalid DSH history position")?);
        }
        _ => params["cursor"] = json!(cursor),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(entries: &[(i64, &str)]) -> Vec<AggregatedMessage> {
        entries
            .iter()
            .map(|&(seq, id)| AggregatedMessage {
                first_seq: seq,
                last_seq: seq,
                message: HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: id.into(),
                    role: "assistant".into(),
                    text: String::new(),
                    blocks: Vec::new(),
                },
            })
            .collect()
    }

    #[test]
    fn reverse_projection_keeps_newest_and_resumes_at_retained_boundary() {
        let mut page = rows(&[(1, "user"), (2, "tool"), (3, "reply")]);
        let next = retain_newest(&mut page, 2, 0, 5, None).unwrap();
        assert_eq!(
            page.iter().map(|entry| entry.first_seq).collect::<Vec<_>>(),
            [2, 3]
        );
        let cursor = ProjectedCursor::decode(&next.0).unwrap().unwrap();
        assert_eq!((cursor.head, cursor.before, cursor.emitted), (5, 2, 0));
    }

    #[test]
    fn reverse_projection_deduplicates_a_split_event_across_pages() {
        let all = rows(&[(1, "user"), (2, "one"), (2, "two"), (2, "three")]);
        let mut previous = None;
        let mut observed = Vec::new();
        loop {
            let mut page = all.clone();
            if let Some(cursor) = previous {
                let cursor: ProjectedCursor = cursor;
                page.retain(|entry| entry.last_seq < cursor.before);
                cursor.remove_replayed(&mut page).unwrap();
            }
            let next = retain_newest(&mut page, 1, 0, 7, previous);
            observed.extend(page.into_iter().map(|entry| entry.message.message_id));
            let Some(next) = next else { break };
            previous = ProjectedCursor::decode(&next.0).unwrap();
        }
        assert_eq!(observed, ["three", "two", "one", "user"]);
    }

    #[test]
    fn aggregate_turns_folds_multi_tool_assistant_turn_into_one_message() {
        let events = vec![
            WireSessionEvent {
                seq: 1,
                kind: "user/message".into(),
                created_at_unix_ms: 1_000,
                data: json!({
                    "id": "u1",
                    "source": {"kind": "user"},
                    "content": [{"type": "text", "text": "check status"}]
                }),
            },
            WireSessionEvent {
                seq: 2,
                kind: "turn/start".into(),
                created_at_unix_ms: 1_010,
                data: json!({"turn": 1}),
            },
            WireSessionEvent {
                seq: 3,
                kind: "assistant/message".into(),
                created_at_unix_ms: 1_100,
                data: json!({
                    "message": {
                        "id": "a1",
                        "content": [
                            {"type": "reasoning", "text": "checking git"},
                            {"type": "tool-call", "id": "c1", "name": "bash", "arguments": {"command": "git status"}}
                        ]
                    }
                }),
            },
            WireSessionEvent {
                seq: 4,
                kind: "tool/result".into(),
                created_at_unix_ms: 1_500,
                data: json!({
                    "callId": "c1",
                    "message": {
                        "source": {"callId": "c1"},
                        "content": [{"type": "text", "text": "clean"}]
                    }
                }),
            },
            WireSessionEvent {
                seq: 5,
                kind: "assistant/message".into(),
                created_at_unix_ms: 2_000,
                data: json!({
                    "message": {
                        "id": "a2",
                        "content": [{"type": "text", "text": "Working tree is clean."}]
                    }
                }),
            },
            WireSessionEvent {
                seq: 6,
                kind: "turn/end".into(),
                created_at_unix_ms: 2_010,
                data: json!({"turn": 1}),
            },
        ];

        let mut projection = Projection::default();
        let aggregated = aggregate_turns(&events, &mut projection);
        assert_eq!(aggregated.len(), 2);
        assert_eq!(aggregated[0].message.role, "user");
        assert_eq!(aggregated[0].message.message_id, "u1");

        let turn = &aggregated[1];
        assert_eq!((turn.first_seq, turn.last_seq), (3, 5));
        assert_eq!(turn.message.role, "assistant");
        assert_eq!(turn.message.message_id, "a2");
        assert_eq!(turn.message.authored_at_unix_ms, 2_000);
        assert_eq!(turn.message.text, "Working tree is clean.");
        // Reasoning + single coalesced ToolActivity + Text block
        assert_eq!(turn.message.blocks.len(), 3);
        match &turn.message.blocks[1] {
            HistoryBlock::ToolActivity(tool) => {
                assert_eq!(tool.call_id, "c1");
                assert_eq!(tool.name, "bash");
                assert_eq!(tool.outcome, ToolOutcome::Succeeded);
                assert!(!tool.result.is_empty());
            }
            other => panic!("expected coalesced tool activity, got {other:?}"),
        }
    }

    #[test]
    fn retain_newest_trims_oldest_when_max_bytes_is_exceeded() {
        let mut page = vec![
            AggregatedMessage {
                first_seq: 1,
                last_seq: 1,
                message: HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: "old".into(),
                    role: "user".into(),
                    text: "a".repeat(3_500),
                    blocks: Vec::new(),
                },
            },
            AggregatedMessage {
                first_seq: 2,
                last_seq: 5,
                message: HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: "newest".into(),
                    role: "assistant".into(),
                    text: "b".repeat(3_500),
                    blocks: Vec::new(),
                },
            },
        ];
        // With a 5 KB max_bytes (4 KB budget), both 3.5 KB messages cannot fit;
        // `old` is trimmed and `newest` is always retained with `before = first_seq`.
        let next = retain_newest(&mut page, 10, 5 * 1024, 5, None).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].message.message_id, "newest");
        let cursor = ProjectedCursor::decode(&next.0).unwrap().unwrap();
        assert_eq!((cursor.head, cursor.before, cursor.emitted), (5, 2, 0));
    }

    #[test]
    fn starts_on_turn_boundary_ignores_internal_context_user_messages() {
        let make = |kind: &str, data: Value| WireSessionEvent {
            seq: 1,
            kind: kind.into(),
            created_at_unix_ms: 0,
            data,
        };
        assert!(starts_on_turn_boundary(&[]));
        assert!(starts_on_turn_boundary(&[make("turn/start", json!({}))]));
        assert!(starts_on_turn_boundary(&[make(
            "user/message",
            json!({"source": {"kind": "user"}}),
        )]));
        assert!(!starts_on_turn_boundary(&[make(
            "user/message",
            json!({"source": {"kind": "todo-reminder"}}),
        )]));
        assert!(!starts_on_turn_boundary(&[make(
            "user/message",
            json!({"source": {"kind": "runtime-context"}}),
        )]));
        assert!(!starts_on_turn_boundary(&[make(
            "assistant/message",
            json!({}),
        )]));
    }
}
