//! Bounded conversation window and cursor algebra for one ACP connection.
//!
//! ACP streams turns as `session/update` notifications and replays a persisted
//! session through `session/load`. Neither carries a message id, so the adapter
//! owns the window: every committed row gets a monotonic `seq` and a
//! deterministic id `acp-msg:<session>:<ordinal>`. Because `Send` assigns the
//! same ordinal a replay would, a message keeps one id across a process restart.
//!
//! A repeated `tool_call_update` appends a new row that reuses the tool card's
//! message id. The cursor therefore always advances (the Hub deduplicates
//! batches by cursor), while a page read collapses the history to one row per
//! message id: the newest content at its newest position.
//!
//! Cursor grammar (see `docs/architecture/acp-adapter.md`):
//!
//! - `seq:<n>` — the newest committed ordinal at a cut; the watch baseline and
//!   the head of every page.
//! - `acp:<cut>:<before>` — an exclusive older bound used to page backwards.
//! - `history-start` / `history-end` — sentinels for a forward read from the
//!   oldest row and a backward read from the newest row.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use whalerein_hub::adapter::AdapterError;
use whalerein_hub::types::{HistoryCursor, HistoryMessage, HistoryPage};

/// Most committed rows retained per session.
pub const MAX_HISTORY_MESSAGES: usize = 500;

/// Most sessions retained before the least recently used idle one is evicted.
pub const MAX_CACHED_SESSIONS: usize = 64;

/// Bound applied to one message's plain text and to one rich text block.
pub const MAX_MESSAGE_TEXT_BYTES: usize = 64 * 1024;

/// Sentinel cursor: read forward from the oldest retained row.
pub const HISTORY_START: &str = "history-start";

/// Sentinel cursor: read backward from the newest retained row.
pub const HISTORY_END: &str = "history-end";

const SEQ_PREFIX: &str = "seq:";
const BEFORE_PREFIX: &str = "acp:";

/// Cursor naming one committed ordinal as the head of a page.
pub fn seq_cursor(seq: u64) -> HistoryCursor {
    HistoryCursor(format!("{SEQ_PREFIX}{seq}"))
}

/// Ordinal named by a `seq:<n>` cursor.
pub fn parse_seq(cursor: &HistoryCursor) -> Option<u64> {
    cursor.0.strip_prefix(SEQ_PREFIX)?.parse().ok()
}

/// Cursor naming an exclusive older bound inside one cut.
pub fn before_cursor(cut: u64, before: u64) -> HistoryCursor {
    HistoryCursor(format!("{BEFORE_PREFIX}{cut}:{before}"))
}

/// `(cut, before)` named by an `acp:<cut>:<before>` cursor.
pub fn parse_before(cursor: &HistoryCursor) -> Option<(u64, u64)> {
    let rest = cursor.0.strip_prefix(BEFORE_PREFIX)?;
    let (cut, before) = rest.split_once(':')?;
    Some((cut.parse().ok()?, before.parse().ok()?))
}

/// Deterministic message identity for one committed ordinal.
pub fn deterministic_message_id(session: &str, ordinal: u64) -> String {
    format!("acp-msg:{session}:{ordinal}")
}

/// Stable identity of one tool card inside a session.
pub fn tool_message_id(session: &str, call_id: &str) -> String {
    format!("acp-tool:{session}:{call_id}")
}

/// Result of committing one row into the window.
#[derive(Clone, Debug)]
pub struct CommittedRow {
    pub message: HistoryMessage,
    pub cursor: HistoryCursor,
    pub seq: u64,
}

struct Row {
    ordinal: u64,
    message: HistoryMessage,
}

struct SessionHistory {
    rows: VecDeque<Row>,
    next_ordinal: u64,
    running: bool,
    last_touch: u64,
}

impl SessionHistory {
    fn new(touch: u64) -> Self {
        Self {
            rows: VecDeque::new(),
            next_ordinal: 1,
            running: false,
            last_touch: touch,
        }
    }

    fn head(&self) -> u64 {
        self.rows.back().map(|row| row.ordinal).unwrap_or(0)
    }

    /// Collapse repeated message ids: keep the newest content at the position
    /// of its newest occurrence, oldest first.
    fn effective_rows(&self) -> Vec<(u64, HistoryMessage)> {
        let mut latest: HashMap<&str, usize> = HashMap::new();
        for (index, row) in self.rows.iter().enumerate() {
            latest.insert(row.message.message_id.as_str(), index);
        }
        let mut ordered: Vec<usize> = latest.values().copied().collect();
        ordered.sort_unstable();
        ordered
            .into_iter()
            .map(|index| {
                let row = &self.rows[index];
                (row.ordinal, row.message.clone())
            })
            .collect()
    }
}

pub struct HistoryStore {
    sessions: Mutex<HashMap<String, SessionHistory>>,
    clock: AtomicU64,
}

impl Default for HistoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryStore {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            clock: AtomicU64::new(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionHistory>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn touch(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// Commit one message, assigning the next ordinal when it has no id.
    pub fn append(&self, session: &str, message: HistoryMessage) -> CommittedRow {
        let touch = self.touch();
        let mut sessions = self.lock();
        let (ordinal, message) = {
            let entry = sessions
                .entry(session.to_string())
                .or_insert_with(|| SessionHistory::new(touch));
            entry.last_touch = touch;
            let ordinal = entry.next_ordinal;
            entry.next_ordinal = entry.next_ordinal.saturating_add(1);
            let mut message = clamp_message(message);
            if message.message_id.is_empty() {
                message.message_id = deterministic_message_id(session, ordinal);
            }
            entry.rows.push_back(Row {
                ordinal,
                message: message.clone(),
            });
            while entry.rows.len() > MAX_HISTORY_MESSAGES {
                entry.rows.pop_front();
            }
            (ordinal, message)
        };
        // Evict after the insert so the cache never grows past its budget.
        evict_if_needed(&mut sessions);
        CommittedRow {
            cursor: seq_cursor(ordinal),
            message,
            seq: ordinal,
        }
    }

    /// Commit a new revision of one identified row (a tool card update).
    ///
    /// The row keeps its message id so readers collapse the revisions, and it
    /// consumes a fresh ordinal so the watch cursor still advances. Superseded
    /// revisions of the same message id are removed in place so chatty tool
    /// progress updates never evict prior user or assistant messages from the
    /// bounded window.
    pub fn append_revision(
        &self,
        session: &str,
        message_id: &str,
        message: HistoryMessage,
    ) -> CommittedRow {
        let touch = self.touch();
        let mut sessions = self.lock();
        let (ordinal, message) = {
            let entry = sessions
                .entry(session.to_string())
                .or_insert_with(|| SessionHistory::new(touch));
            entry.last_touch = touch;
            let ordinal = entry.next_ordinal;
            entry.next_ordinal = entry.next_ordinal.saturating_add(1);
            let mut message = clamp_message(message);
            message.message_id = message_id.to_string();
            entry
                .rows
                .retain(|existing| existing.message.message_id != message_id);
            entry.rows.push_back(Row {
                ordinal,
                message: message.clone(),
            });
            while entry.rows.len() > MAX_HISTORY_MESSAGES {
                entry.rows.pop_front();
            }
            (ordinal, message)
        };
        evict_if_needed(&mut sessions);
        CommittedRow {
            cursor: seq_cursor(ordinal),
            message,
            seq: ordinal,
        }
    }

    /// Ensure an entry exists for a loaded (even if empty) session so LRU
    /// eviction can be distinguished from an empty loaded history.
    pub fn touch_session(&self, session: &str) {
        let touch = self.touch();
        let mut sessions = self.lock();
        let entry = sessions
            .entry(session.to_string())
            .or_insert_with(|| SessionHistory::new(touch));
        entry.last_touch = touch;
        evict_if_needed(&mut sessions);
    }

    /// Whether `session` is currently retained in the bounded cache.
    pub fn has_session(&self, session: &str) -> bool {
        self.lock().contains_key(session)
    }

    /// Newest committed ordinal as a `seq:<n>` cursor. An empty session is
    /// `seq:0`.
    pub fn head(&self, session: &str) -> HistoryCursor {
        seq_cursor(self.head_seq(session))
    }

    pub fn head_seq(&self, session: &str) -> u64 {
        let sessions = self.lock();
        sessions.get(session).map(SessionHistory::head).unwrap_or(0)
    }

    /// Mark whether a session is running. A running session is never evicted.
    pub fn set_running(&self, session: &str, running: bool) {
        let touch = self.touch();
        let mut sessions = self.lock();
        {
            let entry = sessions
                .entry(session.to_string())
                .or_insert_with(|| SessionHistory::new(touch));
            entry.running = running;
            entry.last_touch = touch;
        }
        evict_if_needed(&mut sessions);
    }

    /// Every retained row of one session, oldest first, one row per message id.
    pub fn snapshot(&self, session: &str) -> Vec<HistoryMessage> {
        let sessions = self.lock();
        sessions
            .get(session)
            .map(|entry| {
                entry
                    .effective_rows()
                    .into_iter()
                    .map(|(_, message)| message)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn clear_session(&self, session: &str) {
        self.lock().remove(session);
    }

    pub fn cached_sessions(&self) -> usize {
        self.lock().len()
    }

    /// Read one page at an optional cursor and cut (unbounded byte budget).
    pub fn read(
        &self,
        session: &str,
        cursor: Option<&HistoryCursor>,
        cut: Option<&HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_budgeted(session, cursor, cut, limit, 0)
    }

    /// Read one page at an optional cursor, cut and response byte budget
    /// (`0` = unbounded). Both forward and backward pages stop at the
    /// documented 4/5 byte budget (always keeping at least one row so paging
    /// makes progress) and return a continuation cursor (`seq:<n>` for forward
    /// pages, `acp:<cut>:<before>` for backward pages).
    pub fn read_budgeted(
        &self,
        session: &str,
        cursor: Option<&HistoryCursor>,
        cut: Option<&HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        let limit = limit.max(1);
        let touch = self.touch();
        let mut sessions = self.lock();
        let Some(entry) = sessions.get_mut(session) else {
            let head = cut
                .and_then(parse_seq)
                .map(seq_cursor)
                .unwrap_or_else(|| seq_cursor(0));
            return Ok(HistoryPage {
                messages: Vec::new(),
                head_cursor: Some(head),
                next_cursor: None,
                complete: true,
            });
        };
        entry.last_touch = touch;
        let head = entry.head();
        let embedded_cut = cursor
            .and_then(parse_before)
            .map(|(embedded, _)| embedded.min(head));
        let requested_cut = match cut {
            Some(cursor) => match parse_seq(cursor) {
                Some(value) => value.min(head),
                None => {
                    return Err(AdapterError::Protocol(
                        "ACP history cut is not a seq cursor".into(),
                    ))
                }
            },
            None => embedded_cut.unwrap_or(head),
        };
        let rows = entry.effective_rows();
        match cursor.map(|cursor| cursor.0.as_str()) {
            None | Some(HISTORY_END) => Ok(backward_page(
                &rows,
                requested_cut,
                requested_cut + 1,
                limit,
                max_bytes,
            )),
            Some(HISTORY_START) => Ok(forward_page(&rows, requested_cut, 0, limit, max_bytes)),
            Some(value) => {
                if let Some(seq) = value.strip_prefix(SEQ_PREFIX) {
                    let seq = seq.parse::<u64>().map_err(|_| {
                        AdapterError::Protocol("ACP history cursor is invalid".into())
                    })?;
                    return Ok(forward_page(&rows, requested_cut, seq, limit, max_bytes));
                }
                if let Some((_cut, before)) = value
                    .strip_prefix(BEFORE_PREFIX)
                    .and_then(|rest| rest.split_once(':'))
                    .and_then(|(cut, before)| {
                        Some((cut.parse::<u64>().ok()?, before.parse::<u64>().ok()?))
                    })
                {
                    return Ok(backward_page(
                        &rows,
                        requested_cut,
                        before.saturating_add(1),
                        limit,
                        max_bytes,
                    ));
                }
                Err(AdapterError::Protocol(
                    "ACP history cursor is invalid".into(),
                ))
            }
        }
    }
}

/// Forward page: rows strictly newer than `anchor`, up to the cut, stopping at
/// the 4/5 byte budget when `max_bytes > 0` while always keeping at least one
/// row so paging makes progress.
fn forward_page(
    rows: &[(u64, HistoryMessage)],
    cut: u64,
    anchor: u64,
    limit: usize,
    max_bytes: usize,
) -> HistoryPage {
    let candidates: Vec<&(u64, HistoryMessage)> = rows
        .iter()
        .filter(|(ordinal, _)| *ordinal > anchor && *ordinal <= cut)
        .collect();
    let max_rows = candidates.len().min(limit);
    let take_count = if max_bytes == 0 || max_rows <= 1 {
        max_rows
    } else {
        let budget = (max_bytes / 5).saturating_mul(4).max(1);
        let mut used = 0usize;
        let mut count = 0usize;
        for (_, message) in candidates.iter().take(max_rows) {
            let row_bytes = serde_json::to_vec(message)
                .map(|bytes| bytes.len())
                .unwrap_or_else(|_| message.text.len());
            if count > 0 && used.saturating_add(row_bytes) > budget {
                break;
            }
            used = used.saturating_add(row_bytes);
            count += 1;
        }
        count
    };
    let taken = &candidates[..take_count];
    let more = candidates.len() > taken.len();
    let next_cursor = if more {
        taken.last().map(|(ordinal, _)| seq_cursor(*ordinal))
    } else {
        None
    };
    HistoryPage {
        messages: taken.iter().map(|(_, message)| message.clone()).collect(),
        head_cursor: Some(seq_cursor(cut)),
        next_cursor,
        complete: !more,
    }
}

/// Backward page: the newest `limit` rows strictly older than `upper`,
/// stopping at the 4/5 byte budget when `max_bytes > 0` while always keeping
/// at least the newest row so paging makes progress.
fn backward_page(
    rows: &[(u64, HistoryMessage)],
    cut: u64,
    upper: u64,
    limit: usize,
    max_bytes: usize,
) -> HistoryPage {
    let candidates: Vec<&(u64, HistoryMessage)> = rows
        .iter()
        .filter(|(ordinal, _)| *ordinal < upper && *ordinal <= cut)
        .collect();
    let max_rows = candidates.len().min(limit);
    let take_count = if max_bytes == 0 || max_rows <= 1 {
        max_rows
    } else {
        let budget = (max_bytes / 5).saturating_mul(4).max(1);
        let mut used = 0usize;
        let mut count = 0usize;
        for (_, message) in candidates.iter().rev().take(max_rows) {
            let row_bytes = serde_json::to_vec(message)
                .map(|bytes| bytes.len())
                .unwrap_or_else(|_| message.text.len());
            if count > 0 && used.saturating_add(row_bytes) > budget {
                break;
            }
            used = used.saturating_add(row_bytes);
            count += 1;
        }
        count
    };
    let take_from = candidates.len().saturating_sub(take_count);
    let page = &candidates[take_from..];
    let has_older = take_from > 0;
    let next_cursor = if has_older {
        page.first()
            .map(|(ordinal, _)| before_cursor(cut, ordinal.saturating_sub(1)))
    } else {
        None
    };
    HistoryPage {
        messages: page.iter().map(|(_, message)| message.clone()).collect(),
        head_cursor: Some(seq_cursor(cut)),
        complete: next_cursor.is_none(),
        next_cursor,
    }
}

/// Evict the least recently used idle session while the cache is over budget.
fn evict_if_needed(sessions: &mut HashMap<String, SessionHistory>) {
    while sessions.len() > MAX_CACHED_SESSIONS {
        let victim = sessions
            .iter()
            .filter(|(_, entry)| !entry.running)
            .min_by_key(|(_, entry)| entry.last_touch)
            .map(|(session, _)| session.clone());
        match victim {
            Some(session) => {
                sessions.remove(&session);
            }
            // Every cached session is running: keep them all rather than
            // dropping a live conversation's window.
            None => break,
        }
    }
}

/// Clamp every text field of one message to the retained budget.
fn clamp_message(mut message: HistoryMessage) -> HistoryMessage {
    message.text = clamp_text(std::mem::take(&mut message.text));
    for block in &mut message.blocks {
        clamp_block(block);
    }
    message
}

fn clamp_block(block: &mut whalerein_hub::types::HistoryBlock) {
    use whalerein_hub::types::HistoryBlock;
    match block {
        HistoryBlock::Text { text } | HistoryBlock::Reasoning { text } => {
            *text = clamp_text(std::mem::take(text));
        }
        HistoryBlock::ToolActivity(activity) => {
            if let Some(summary) = activity.summary.take() {
                activity.summary = Some(clamp_text(summary));
            }
            if let Some(progress) = activity.progress.take() {
                activity.progress = Some(clamp_text(progress));
            }
            for part in &mut activity.result {
                if let whalerein_hub::types::ToolResultPart::Text { text } = part {
                    *text = clamp_text(std::mem::take(text));
                }
            }
        }
        HistoryBlock::Notice(notice) => {
            if let Some(summary) = notice.summary.take() {
                notice.summary = Some(clamp_text(summary));
            }
        }
        HistoryBlock::Attachment(_) => {}
    }
}

/// Truncate at a UTF-8 boundary and mark the truncation.
pub fn clamp_text(text: String) -> String {
    clamp_text_to(text, MAX_MESSAGE_TEXT_BYTES)
}

/// Truncate at a UTF-8 boundary within `max_bytes` and mark the truncation.
pub fn clamp_text_to(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n…[truncated]");
    text
}
