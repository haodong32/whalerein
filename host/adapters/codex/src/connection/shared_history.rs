//! History window and cursor helpers shared by read and watch paths.
//!
//! The pinned protocol has no orderable sequence for history, so a page is
//! described by opaque item-id cursors: `codex-item:<id>` names a committed item
//! and `codex-before:<id>` is its exclusive older bound. A watch opens at a cut
//! cursor and forwards batches newer than it.
//!
//! Reading history never resumes the thread: `thread/turns/list` pages persisted
//! turns without taking the thread over, and `thread/read` is the documented
//! fallback when the list verb requires `experimentalApi`. The adapter therefore
//! cannot race a Codex Desktop or CLI session that uses the same profile.

use super::{HistoryCursor, HistoryMessage, HistoryPage};
use serde_json::json;
use std::collections::VecDeque;

pub(super) const EMPTY: &str = "codex-empty";
const ITEM: &str = "codex-item:";
const BEFORE: &str = "codex-before:";

pub(super) fn empty_cursor() -> HistoryCursor {
    HistoryCursor(EMPTY.into())
}

pub(super) fn item_cursor(message: &HistoryMessage) -> HistoryCursor {
    HistoryCursor(format!("{ITEM}{}", message.message_id))
}

/// Message id encoded in an item history cursor, when the cursor names one.
pub(super) fn cursor_message_id(cursor: &HistoryCursor) -> Option<&str> {
    cursor.0.strip_prefix(ITEM)
}

pub(super) struct Window<'a> {
    cut: Option<HistoryCursor>,
    reached_cut: bool,
    anchor: Option<&'a str>,
    found_anchor: bool,
    forward: bool,
    messages: VecDeque<HistoryMessage>,
    limit: usize,
    more: bool,
}

impl<'a> Window<'a> {
    pub(super) fn try_new(
        cursor: Option<&'a HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<Self, super::AdapterError> {
        let (forward, anchor) = match cursor.map(|cursor| cursor.0.as_str()) {
            None => (false, None),
            Some(EMPTY) => (true, None),
            Some(value) => {
                if let Some(id) = value.strip_prefix(ITEM).filter(|id| !id.is_empty()) {
                    (true, Some(id))
                } else if let Some(id) = value.strip_prefix(BEFORE).filter(|id| !id.is_empty()) {
                    (false, Some(id))
                } else {
                    return Err(super::AdapterError::Protocol(
                        "Codex history cursor is invalid".into(),
                    ));
                }
            }
        };
        Ok(Self {
            reached_cut: cut.is_none(),
            cut,
            anchor,
            found_anchor: anchor.is_none(),
            forward,
            messages: VecDeque::new(),
            limit: limit.max(1),
            more: false,
        })
    }

    pub(super) fn is_empty_cut(&self) -> bool {
        self.cut.as_ref().is_some_and(|cut| cut.0 == EMPTY)
    }

    pub(super) fn mark_empty_cut(&mut self) {
        self.reached_cut = true;
    }

    pub(super) fn push(&mut self, message: HistoryMessage) -> bool {
        if !self.reached_cut {
            self.reached_cut = self.cut.as_ref().and_then(|cut| cut.0.strip_prefix(ITEM))
                == Some(message.message_id.as_str());
            if !self.reached_cut {
                return true;
            }
        }
        if self.cut.is_none() {
            self.cut = Some(item_cursor(&message));
        }
        if self.anchor == Some(message.message_id.as_str()) {
            self.found_anchor = true;
            return !self.forward;
        }
        if !self.forward && !self.found_anchor {
            return true;
        }
        if self.messages.len() == self.limit {
            self.more = true;
            if !self.forward {
                return false;
            }
            self.messages.pop_front();
        }
        self.messages.push_back(message);
        true
    }

    pub(super) fn finish(self) -> Option<HistoryPage> {
        if !self.reached_cut || !self.found_anchor {
            return None;
        }
        let next_cursor = if self.more {
            if self.forward {
                self.messages.front().map(item_cursor)
            } else {
                self.messages
                    .back()
                    .map(|row| HistoryCursor(format!("{BEFORE}{}", row.message_id)))
            }
        } else {
            None
        };
        Some(HistoryPage {
            messages: self.messages.into_iter().rev().collect(),
            head_cursor: Some(self.cut.unwrap_or_else(empty_cursor)),
            complete: next_cursor.is_none(),
            next_cursor,
        })
    }
}

/// Collect a complete turn/item scan into a caller-supplied window.
///
/// `visit` returns whether the scan should continue. Active turns are not part
/// of committed history and are skipped.
pub(super) fn visit_turns(
    turns: impl IntoIterator<Item = super::NativeTurn>,
    mut visit: impl FnMut(HistoryMessage) -> bool,
) {
    for turn in turns.into_iter().filter(|turn| turn.status != "inProgress") {
        for item in turn.items.iter().rev() {
            if let Some(message) = super::item_to_message(item) {
                if !visit(message) {
                    return;
                }
            }
        }
    }
}

/// Turn page request body used by both `thread/turns/list` scans.
pub(super) fn turns_page(thread_id: &str, limit: u32, cursor: Option<&str>) -> serde_json::Value {
    let mut params = json!({
        "threadId": thread_id,
        "limit": limit,
        "itemsView": "full",
        "sortDirection": "desc",
    });
    if let Some(cursor) = cursor {
        params["cursor"] = json!(cursor);
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str) -> HistoryMessage {
        HistoryMessage {
            message_id: id.into(),
            delivery_id: None,
            role: "user".into(),
            text: String::new(),
            origin_attempt: None,
            authored_at_unix_ms: 0,
            blocks: Vec::new(),
        }
    }

    fn page(cursor: Option<&HistoryCursor>, cut: HistoryCursor, limit: usize) -> HistoryPage {
        let mut window = Window::try_new(cursor, Some(cut), limit).unwrap();
        for id in ["new", "three", "two", "one"] {
            if !window.push(message(id)) {
                break;
            }
        }
        window.finish().unwrap()
    }

    #[test]
    fn shared_history_keeps_the_same_cut_when_paging_older() {
        let cut = HistoryCursor(format!("{ITEM}three"));
        let first = page(None, cut.clone(), 2);
        assert_eq!(first.head_cursor.as_ref(), Some(&cut));
        assert_eq!(
            first
                .messages
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            ["two", "three"]
        );
        let older = page(first.next_cursor.as_ref(), cut.clone(), 2);
        assert_eq!(older.head_cursor, Some(cut));
        assert_eq!(older.messages[0].message_id, "one");
        assert!(older.complete);
    }

    #[test]
    fn shared_history_forward_burst_pages_without_a_gap() {
        let anchor = HistoryCursor(format!("{ITEM}zero"));
        let mut window = Window::try_new(Some(&anchor), None, 20).unwrap();
        for id in (1..=30).rev() {
            window.push(message(&format!("m{id}")));
        }
        window.push(message("zero"));
        let first = window.finish().unwrap();
        assert_eq!(first.messages.len(), 20);
        assert_eq!(first.messages.first().unwrap().message_id, "m1");
        assert_eq!(first.messages.last().unwrap().message_id, "m20");
        assert_eq!(first.next_cursor.as_ref().unwrap().0, format!("{ITEM}m20"));

        let mut second = Window::try_new(first.next_cursor.as_ref(), None, 20).unwrap();
        for id in (21..=30).rev() {
            second.push(message(&format!("m{id}")));
        }
        second.push(message("m20"));
        let second = second.finish().unwrap();
        assert_eq!(second.messages.first().unwrap().message_id, "m21");
        assert_eq!(second.messages.last().unwrap().message_id, "m30");
        assert!(second.complete);
    }

    #[test]
    fn shared_history_repairs_forward_without_including_the_anchor() {
        let anchor = HistoryCursor(format!("{ITEM}one"));
        let cut = HistoryCursor(format!("{ITEM}three"));
        let first = page(Some(&anchor), cut.clone(), 1);
        assert_eq!(first.messages[0].message_id, "two");
        let final_page = page(first.next_cursor.as_ref(), cut, 2);
        assert_eq!(final_page.messages[0].message_id, "three");
        assert!(final_page.complete);
    }

    #[test]
    fn invalid_cursors_are_rejected_and_empty_cuts_finish_cleanly() {
        let invalid = HistoryCursor("bogus".into());
        assert!(Window::try_new(Some(&invalid), None, 5).is_err());
        let mut window = Window::try_new(None, Some(empty_cursor()), 5).unwrap();
        assert!(window.is_empty_cut());
        window.mark_empty_cut();
        let page = window.finish().unwrap();
        assert!(page.messages.is_empty());
        assert_eq!(page.head_cursor, Some(empty_cursor()));
        assert!(page.complete);
        assert_eq!(
            cursor_message_id(&HistoryCursor(format!("{ITEM}x"))),
            Some("x")
        );
        assert_eq!(cursor_message_id(&empty_cursor()), None);
    }

    #[test]
    fn turn_visits_skip_active_turns_and_stop_on_request() {
        let turns = |items: Vec<(&str, &str, &str)>| {
            items
                .into_iter()
                .map(|(id, status, item)| super::super::NativeTurn {
                    id: id.into(),
                    status: status.into(),
                    items: vec![serde_json::from_value(json!({
                        "type": "userMessage",
                        "id": item,
                        "content": [{"type": "text", "text": "hello"}],
                    }))
                    .unwrap()],
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        };
        let mut seen = Vec::new();
        visit_turns(
            turns(vec![
                ("t2", "completed", "b"),
                ("t1", "inProgress", "skipped"),
            ]),
            |message| {
                seen.push(message.message_id);
                true
            },
        );
        assert_eq!(seen, ["b"]);
        let mut count = 0;
        visit_turns(
            turns(vec![("t1", "completed", "a"), ("t2", "completed", "b")]),
            |_| {
                count += 1;
                false
            },
        );
        assert_eq!(count, 1);
        assert_eq!(turns_page("thread", 7, Some("c"))["cursor"], json!("c"));
        assert!(turns_page("thread", 7, None).get("cursor").is_none());
    }
}
