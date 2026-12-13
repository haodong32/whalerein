use std::collections::HashSet;

use serde_json::{json, Value};
use whalerein_hub::{AdapterError, HistoryCursor, HistoryMessage, HistoryPage, NativeSessionId};

use super::{history_cursor, DshConnection};
use crate::events::{is_retry_lifecycle_event, Projection};
use crate::protocol::{HistoryResult, WireSessionEvent};

const PROJECTED_CURSOR_PREFIX: &str = "dsh-projected:";
const RETRY_SEED_PAGE_LIMIT: usize = 200;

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

    fn remove_replayed(
        &self,
        messages: &mut Vec<(i64, HistoryMessage)>,
    ) -> Result<(), AdapterError> {
        let available = messages
            .iter()
            .rev()
            .take_while(|(seq, _)| *seq == self.before - 1)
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

/// A native page counts user and assistant records. Tool results and notices
/// also occupy public rows, so use the first retained row to resume instead of
/// jumping to the native page boundary and skipping the omitted older rows.
fn retain_newest(
    messages: &mut Vec<(i64, HistoryMessage)>,
    limit: usize,
    head: i64,
    previous: Option<ProjectedCursor>,
) -> Option<HistoryCursor> {
    if messages.len() <= limit {
        return None;
    }
    let start = messages.len() - limit;
    let first_retained = messages[start].0;
    let split_event = messages[start - 1].0 == first_retained;
    let boundary = if split_event {
        let retained = messages[start..]
            .iter()
            .take_while(|(seq, _)| *seq == first_retained)
            .count();
        let before = first_retained + 1;
        let previous = previous
            .filter(|cursor| cursor.before == before)
            .map_or(0, |cursor| cursor.emitted);
        ProjectedCursor {
            head,
            before,
            emitted: previous + retained,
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
    ) -> Result<HistoryPage, AdapterError> {
        let limit = limit.clamp(1, 500);
        let mut params = json!({"session_id": session.0, "limit": limit});
        let cut = cut
            .filter(|cut| !matches!(cut.0.as_str(), "history-start" | "history-end"))
            .map(|cut| sequence(&cut.0, "invalid DSH history cut"))
            .transpose()?;
        let projected = cursor
            .as_ref()
            .map(|cursor| ProjectedCursor::decode(&cursor.0))
            .transpose()?
            .flatten();
        let projection_windows = self.hello.supports("session.history_before_seq");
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
        let result: HistoryResult = self.call("session.history", params).await?;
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
        let mut projection = self
            .seed_projection(session, &result, reverse, after_seq)
            .await?;
        let mut messages: Vec<_> = result
            .events
            .iter()
            .flat_map(|event| {
                projection
                    .messages(event)
                    .into_iter()
                    .map(move |message| (event.seq, message))
            })
            .collect();
        if let Some(boundary) = projected {
            boundary.remove_replayed(&mut messages)?;
        }
        let mut next_cursor = result.next_cursor.map(HistoryCursor);
        let mut complete = !result.has_more;
        if projection_windows && reverse && messages.len() > limit {
            let head = result
                .head_seq
                .ok_or_else(|| AdapterError::Protocol("DSH history cut is missing".into()))?;
            next_cursor = retain_newest(&mut messages, limit, head, projected);
            complete = false;
        }
        Ok(HistoryPage {
            head_cursor: result.head_seq.map(history_cursor),
            messages: messages.into_iter().map(|(_, message)| message).collect(),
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

    fn rows(entries: &[(i64, &str)]) -> Vec<(i64, HistoryMessage)> {
        entries
            .iter()
            .map(|&(seq, id)| {
                (
                    seq,
                    HistoryMessage {
                        origin_attempt: None,
                        authored_at_unix_ms: 0,
                        message_id: id.into(),
                        role: "assistant".into(),
                        text: String::new(),
                        blocks: Vec::new(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn reverse_projection_keeps_newest_and_resumes_at_retained_boundary() {
        let mut page = rows(&[(1, "user"), (2, "tool"), (3, "reply")]);
        let next = retain_newest(&mut page, 2, 5, None).unwrap();
        assert_eq!(page.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [2, 3]);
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
                page.retain(|(seq, _)| *seq < cursor.before);
                cursor.remove_replayed(&mut page).unwrap();
            }
            let next = retain_newest(&mut page, 1, 7, previous);
            observed.extend(page.into_iter().map(|(_, message)| message.message_id));
            let Some(next) = next else { break };
            previous = ProjectedCursor::decode(&next.0).unwrap();
        }
        assert_eq!(observed, ["three", "two", "one", "user"]);
    }
}
