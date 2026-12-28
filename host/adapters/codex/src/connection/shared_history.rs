//! Read-only observation of a Codex thread owned by another client.

use super::{
    failure_to_error, history_reject_to_error, item_to_message, method, AdapterError, Duration,
    HistoryCursor, HistoryMessage, HistoryPage, Interests, NativeSessionId, RpcClient, SourceEvent,
    ThreadReadResult, TurnsListResult, WatchStream,
};
use serde_json::json;
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::mpsc;

pub(super) const EMPTY: &str = "codex-empty";
const ITEM: &str = "codex-item:";
const BEFORE: &str = "codex-before:";
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const UPDATE_MESSAGES: usize = 20;

/// Walk committed items newest first, retaining only the caller's window.
///
/// The pinned 0.130.0 protocol has no working per-item read verb:
/// `thread/turns/items/list` is reserved but answers `-32601`, and
/// `thread/items/list` is not in the client request union at all. The
/// read-only observer therefore reads full turns from the same
/// `thread/turns/list` verb the read-write scan uses (without resuming the
/// thread) and falls back to `thread/read` when the list verb is unavailable.
async fn scan(
    rpc: &RpcClient,
    session: &NativeSessionId,
    mut visit: impl FnMut(HistoryMessage) -> bool,
) -> Result<(), AdapterError> {
    let mut turn_cursor: Option<String> = None;
    loop {
        let mut params = json!({
            "threadId": session.0,
            "limit": 8,
            "itemsView": "full",
            "sortDirection": "desc",
        });
        if let Some(cursor) = &turn_cursor {
            params["cursor"] = json!(cursor);
        }
        let result = rpc
            .request(method::THREAD_TURNS_LIST, params)
            .await
            .map_err(failure_to_error)?;
        match result {
            Ok(value) => {
                let turns: TurnsListResult = serde_json::from_value(value)
                    .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                for turn in turns.data.iter().filter(|turn| turn.status != "inProgress") {
                    for item in turn.items.iter().rev() {
                        if let Some(message) = item_to_message(item) {
                            if !visit(message) {
                                return Ok(());
                            }
                        }
                    }
                }
                let Some(next) = turns.next_cursor else {
                    return Ok(());
                };
                if turn_cursor.as_deref() == Some(next.as_str()) {
                    return Err(AdapterError::Protocol("Codex turn cursor stalled".into()));
                }
                turn_cursor = Some(next);
            }
            Err(error) => {
                // A thread created before its first turn has no rollout yet;
                // the read-write path projects it as empty history, so the
                // shared observer must agree instead of failing the read.
                if error.message.contains("not materialized") {
                    return Ok(());
                }
                if turn_cursor.is_none() && error.message.contains("requires experimentalApi") {
                    return scan_thread_read(rpc, session, visit).await;
                }
                return Err(history_reject_to_error(error));
            }
        }
    }
}

/// Fallback for a server that does not expose the experimental turns list:
/// `thread/read` returns the stored turns with their full items without
/// resuming or taking over the thread.
async fn scan_thread_read(
    rpc: &RpcClient,
    session: &NativeSessionId,
    mut visit: impl FnMut(HistoryMessage) -> bool,
) -> Result<(), AdapterError> {
    let result = rpc
        .request(
            method::THREAD_READ,
            json!({"threadId": session.0, "includeTurns": true}),
        )
        .await
        .map_err(failure_to_error)?;
    let value = match result {
        Ok(value) => value,
        Err(error) if error.message.contains("not materialized") => return Ok(()),
        Err(error) => return Err(history_reject_to_error(error)),
    };
    let read: ThreadReadResult =
        serde_json::from_value(value).map_err(|error| AdapterError::Protocol(error.to_string()))?;
    for turn in read
        .thread
        .turns
        .iter()
        .rev()
        .filter(|turn| turn.status != "inProgress")
    {
        for item in turn.items.iter().rev() {
            if let Some(message) = item_to_message(item) {
                if !visit(message) {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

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
    ) -> Result<Self, AdapterError> {
        let (forward, anchor) = match cursor.map(|cursor| cursor.0.as_str()) {
            None => (false, None),
            Some(EMPTY) => (true, None),
            Some(value) => {
                if let Some(id) = value.strip_prefix(ITEM).filter(|id| !id.is_empty()) {
                    (true, Some(id))
                } else if let Some(id) = value.strip_prefix(BEFORE).filter(|id| !id.is_empty()) {
                    (false, Some(id))
                } else {
                    return Err(AdapterError::Protocol(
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

async fn window(
    rpc: &RpcClient,
    session: &NativeSessionId,
    cursor: Option<&HistoryCursor>,
    cut: Option<HistoryCursor>,
    limit: usize,
) -> Result<Option<HistoryPage>, AdapterError> {
    let mut window = Window::try_new(cursor, cut, limit)?;
    if window.is_empty_cut() {
        window.mark_empty_cut();
    } else {
        scan(rpc, session, |message| window.push(message)).await?;
    }
    Ok(window.finish())
}

pub(super) async fn history(
    rpc: &RpcClient,
    session: &NativeSessionId,
    cursor: Option<&HistoryCursor>,
    cut: Option<HistoryCursor>,
    limit: usize,
) -> Result<HistoryPage, AdapterError> {
    window(rpc, session, cursor, cut, limit)
        .await?
        .ok_or_else(|| AdapterError::Protocol("Codex history position no longer exists".into()))
}

fn is_terminal_history_error(error: &AdapterError) -> bool {
    if matches!(
        error,
        AdapterError::Rejected(crate::types::RejectCode::NotFound)
    ) {
        return true;
    }
    let message = error.to_string().to_lowercase();
    message.contains("not found")
        || message.contains("notfound")
        || message.contains("no such")
        || message.contains("invalid thread")
}

pub(super) async fn watch(
    rpc: Arc<RpcClient>,
    session: NativeSessionId,
    interests: Interests,
) -> Result<WatchStream, AdapterError> {
    let baseline = history(&rpc, &session, None, None, 1)
        .await?
        .head_cursor
        .expect("every shared history page has a head");
    let mut cursor = baseline.clone();
    let (sender, events) = mpsc::channel(4);
    tokio::spawn(async move {
        let reset_reason = loop {
            let result = tokio::select! {
                _ = sender.closed() => return,
                result = async {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    window(&rpc, &session, Some(&cursor), None, UPDATE_MESSAGES).await
                } => result,
            };
            let page = match result {
                Ok(Some(page)) => page,
                Ok(None) => break "history_position_changed",
                Err(error) if is_terminal_history_error(&error) => break "history_not_found",
                Err(_) if rpc.is_alive() => continue,
                Err(_) => break "source_disconnected",
            };
            if let Some(last) = page.messages.last() {
                let next = item_cursor(last);
                if interests.conversation {
                    let event = SourceEvent::HistoryBatch {
                        session: session.clone(),
                        from: Some(cursor),
                        messages: page.messages,
                        cursor: next.clone(),
                    };
                    if sender.send(event).await.is_err() {
                        return;
                    }
                }
                cursor = next;
            }
        };
        if interests.conversation {
            let _ = sender
                .send(SourceEvent::HistoryReset {
                    session,
                    reason: reset_reason.into(),
                })
                .await;
        }
        // Drop the sender after the terminal reset so the consumer observes the
        // end of the stream. Waiting for the receiver to close instead kept a
        // watch (and its Hub permit) alive after the native RPC was gone.
    });
    Ok(WatchStream {
        baseline: Some(baseline),
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reader(mpsc::UnboundedReceiver<serde_json::Value>);

    #[async_trait::async_trait]
    impl crate::transport::JsonReader for Reader {
        async fn read(
            &mut self,
        ) -> Result<Option<serde_json::Value>, crate::transport::TransportError> {
            Ok(self.0.recv().await)
        }
    }

    struct Writer(mpsc::UnboundedSender<serde_json::Value>, usize);

    #[async_trait::async_trait]
    impl crate::transport::JsonWriter for Writer {
        async fn write(
            &mut self,
            request: serde_json::Value,
        ) -> Result<(), crate::transport::TransportError> {
            let result = match request["method"].as_str() {
                Some("thread/turns/list") => {
                    assert_eq!(request["params"]["itemsView"], "full");
                    self.1 += 1;
                    if self.1 == 3 {
                        self.0.send(json!({
                            "id": request["id"],
                            "error": {"code": -32000, "message": "temporary history read failure"}
                        })).unwrap();
                        return Ok(());
                    }
                    let active = if self.1 < 3 {
                        "inProgress"
                    } else {
                        "completed"
                    };
                    // Full items ride the turn page; the pinned 0.130.0 server
                    // has no per-item list verb (`thread/turns/items/list`
                    // returns -32601), so a separate items call is wrong.
                    json!({"data": [
                        {"id": "later", "status": active, "items": [{"type": "userMessage", "id": "two"}]},
                        {"id": "earlier", "status": "completed", "items": [{"type": "userMessage", "id": "one"}]},
                    ]})
                }
                Some("thread/items/list") => {
                    // Not part of the pinned 0.130.0 client request union.
                    self.0
                        .send(json!({
                            "id": request["id"],
                            "error": {"code": -32601, "message": "unsupported method thread/items/list"}
                        }))
                        .unwrap();
                    return Ok(());
                }
                _ => panic!("expected a bounded native history request"),
            };
            self.0
                .send(json!({"id": request["id"], "result": result}))
                .unwrap();
            Ok(())
        }

        async fn close(&mut self) {}
    }

    #[tokio::test]
    async fn shared_history_watch_reads_without_taking_over_the_writer() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (rpc, _requests) = RpcClient::start(
            Box::new(Writer(sender, 0)),
            Box::new(Reader(receiver)),
            Duration::from_secs(1),
        );
        let session = NativeSessionId("thread".into());
        let mut observation = watch(
            Arc::clone(&rpc),
            session.clone(),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();
        let baseline = observation.baseline.take().unwrap();
        let first = history(&rpc, &session, None, Some(baseline.clone()), 20)
            .await
            .unwrap();
        assert_eq!(first.messages.len(), 1);
        assert_eq!(first.messages[0].message_id, "one");
        let update = tokio::time::timeout(
            POLL_INTERVAL * 2 + Duration::from_secs(3),
            observation.events.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        let SourceEvent::HistoryBatch {
            from,
            messages,
            cursor,
            ..
        } = update
        else {
            panic!("expected a committed history batch");
        };
        assert_eq!(from, Some(baseline));
        assert_eq!(messages[0].message_id, "two");
        assert_eq!(cursor, item_cursor(&messages[0]));
    }

    #[test]
    fn terminal_history_errors_are_recognized() {
        assert!(is_terminal_history_error(&AdapterError::Protocol(
            "thread not found".into()
        )));
        assert!(is_terminal_history_error(&AdapterError::Protocol(
            "invalid thread id: thr-1".into()
        )));
        assert!(is_terminal_history_error(&AdapterError::Rejected(
            crate::types::RejectCode::NotFound
        )));
        assert!(!is_terminal_history_error(&AdapterError::Protocol(
            "temporary history read failure".into()
        )));
    }

    fn page(cursor: Option<&HistoryCursor>, cut: HistoryCursor, limit: usize) -> HistoryPage {
        let mut window = Window::try_new(cursor, Some(cut), limit).unwrap();
        for id in ["new", "three", "two", "one"] {
            if !window.push(HistoryMessage {
                message_id: id.into(),
                role: "user".into(),
                text: String::new(),
                origin_attempt: None,
                authored_at_unix_ms: 0,
                blocks: Vec::new(),
            }) {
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
            let message = HistoryMessage {
                message_id: format!("m{id}"),
                role: "user".into(),
                text: String::new(),
                origin_attempt: None,
                authored_at_unix_ms: 0,
                blocks: Vec::new(),
            };
            window.push(message);
        }
        window.push(HistoryMessage {
            message_id: "zero".into(),
            role: "user".into(),
            text: String::new(),
            origin_attempt: None,
            authored_at_unix_ms: 0,
            blocks: Vec::new(),
        });
        let first = window.finish().unwrap();
        assert_eq!(first.messages.len(), 20);
        assert_eq!(first.messages.first().unwrap().message_id, "m1");
        assert_eq!(first.messages.last().unwrap().message_id, "m20");
        assert_eq!(first.next_cursor.as_ref().unwrap().0, format!("{ITEM}m20"));

        let mut second = Window::try_new(first.next_cursor.as_ref(), None, 20).unwrap();
        for id in (21..=30).rev() {
            second.push(HistoryMessage {
                message_id: format!("m{id}"),
                role: "user".into(),
                text: String::new(),
                origin_attempt: None,
                authored_at_unix_ms: 0,
                blocks: Vec::new(),
            });
        }
        second.push(HistoryMessage {
            message_id: "m20".into(),
            role: "user".into(),
            text: String::new(),
            origin_attempt: None,
            authored_at_unix_ms: 0,
            blocks: Vec::new(),
        });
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
}
