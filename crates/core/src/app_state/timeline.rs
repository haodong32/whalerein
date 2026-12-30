//! Timeline and preview merge policies.
//!
//! The client keeps one ordered timeline built from three sources: committed
//! history pages, committed live messages and optimistic local submissions. The
//! merge rules are pure so every transition is unit-testable without a Host.

use crate::conversation::{
    AttemptOutcome, AttemptRef, ConversationMessage, MessageRole, ViewUpdate,
};

use crate::app_state::backend::SendAttachments;
use crate::app_state::policy::{committed_block_payload, normalize_tool_summary, tool_state};
use crate::app_state::snapshot::{
    AppRemoteEntryKind, BlockPayload, ItemRole, ItemState, LivePreview, PreviewBlock, PreviewKind,
    TimelineBlock, TimelineItem, ToolRunState, ToolView,
};

/// Map one committed Core message into the display timeline item.
pub(crate) fn item_from_message(
    message: &ConversationMessage,
    attempt: Option<&AttemptRef>,
) -> TimelineItem {
    let role = match message.role {
        MessageRole::User => ItemRole::User,
        MessageRole::Assistant => ItemRole::Assistant,
        MessageRole::Tool => ItemRole::Tool,
        MessageRole::Notice => ItemRole::Notice,
        _ => ItemRole::System,
    };
    let blocks: Vec<TimelineBlock> = message
        .blocks
        .iter()
        .filter_map(|block| {
            let payload = committed_block_payload(block.content.as_ref())?;
            Some(TimelineBlock {
                block_id: block.block_id.clone(),
                streaming: false,
                payload,
            })
        })
        .collect();
    TimelineItem {
        item_id: message.message_id.clone(),
        role,
        state: ItemState::Committed,
        blocks,
        authored_at_unix_ms: message.authored_at_unix_ms,
        attempt_id: attempt.map(|attempt| attempt.attempt_id.clone()),
        client_id: None,
        operation_id: None,
        turn_duration_ms: None,
        is_work_only: false,
    }
    .with_derived_markers()
}

/// Build the optimistic user item shown before the Host confirms it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn optimistic_user_item(
    client_id: &str,
    text: &str,
    authored_at_unix_ms: i64,
) -> TimelineItem {
    optimistic_user_item_with_attachments(
        client_id,
        text,
        &SendAttachments::default(),
        authored_at_unix_ms,
    )
}

/// Build the optimistic user item carrying its in-flight attachments before the
/// Host confirms it.
pub(crate) fn optimistic_user_item_with_attachments(
    client_id: &str,
    text: &str,
    attachments: &SendAttachments,
    authored_at_unix_ms: i64,
) -> TimelineItem {
    let mut blocks =
        Vec::with_capacity(attachments.local_uploads.len() + attachments.remote_refs.len() + 1);
    for upload in &attachments.local_uploads {
        blocks.push(TimelineBlock {
            block_id: format!("{client_id}:upload:{}", upload.id),
            streaming: false,
            payload: BlockPayload::Attachment {
                media_type: upload.media_type.clone(),
                name: upload.name.clone(),
                size: upload.size_bytes,
                available: false,
                reference: String::new(),
                cache_key: String::new(),
                width: 0,
                height: 0,
                local_path: Some(
                    upload
                        .thumbnail_path
                        .clone()
                        .unwrap_or_else(|| upload.staging_path.clone()),
                ),
            },
        });
    }
    for remote in &attachments.remote_refs {
        let media_type = match remote.kind {
            AppRemoteEntryKind::Directory => "inode/directory",
            AppRemoteEntryKind::Image => "image/*",
            AppRemoteEntryKind::File => "application/octet-stream",
        };
        blocks.push(TimelineBlock {
            block_id: format!("{client_id}:remote:{}", remote.id),
            streaming: false,
            payload: BlockPayload::Attachment {
                media_type: media_type.to_owned(),
                name: remote.display_path.clone(),
                size: 0,
                available: false,
                reference: String::new(),
                cache_key: String::new(),
                width: 0,
                height: 0,
                local_path: None,
            },
        });
    }
    if !text.trim().is_empty() || blocks.is_empty() {
        blocks.push(TimelineBlock {
            block_id: format!("{client_id}:text"),
            streaming: false,
            payload: BlockPayload::Text {
                text: text.to_owned(),
            },
        });
    }
    TimelineItem {
        item_id: client_id.to_owned(),
        role: ItemRole::User,
        state: ItemState::Pending,
        blocks,
        authored_at_unix_ms,
        attempt_id: None,
        client_id: Some(client_id.to_owned()),
        operation_id: None,
        turn_duration_ms: None,
        is_work_only: false,
    }
    .with_derived_markers()
}

/// Text of the first text block, used only for optimistic reconciliation.
pub(crate) fn text_of(item: &TimelineItem) -> Option<&str> {
    item.blocks.iter().find_map(|block| match &block.payload {
        BlockPayload::Text { text } => Some(text.as_str()),
        _ => None,
    })
}

pub(crate) fn is_optimistic(item: &TimelineItem) -> bool {
    item.client_id.is_some() && !matches!(item.state, ItemState::Committed)
}

/// Merge committed messages while keeping optimistic submissions at the end.
pub(crate) fn resort(items: &mut [TimelineItem]) {
    // Stable sort keeps optimistic submissions in arrival order while
    // committed items follow their authoritative timestamp.
    items.sort_by_key(|item| (is_optimistic(item), item.authored_at_unix_ms));
}

fn is_terminal_tool_state(state: ToolRunState) -> bool {
    matches!(
        state,
        ToolRunState::Succeeded
            | ToolRunState::Failed
            | ToolRunState::Interrupted
            | ToolRunState::Abandoned
    )
}

struct SettledTool {
    state: ToolRunState,
    failure_code: Option<String>,
    output: Option<String>,
    summary: Option<String>,
    questions: Vec<crate::app_state::snapshot::ToolQuestion>,
}

/// Fold standalone tool rows into matching `call_id` entries so a tool call
/// never renders twice (e.g. an embedded `Assistant` tool block plus a
/// standalone `tool/call` or `tool/result` row) and a completed tool never
/// stays rendered as a stale preparing/running row.
fn coalesce_tool_calls(items: &mut Vec<TimelineItem>) {
    let mut embedded_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items.iter() {
        if item.role != ItemRole::Assistant {
            continue;
        }
        for block in &item.blocks {
            if let BlockPayload::Tool { call_id, .. } = &block.payload {
                if !call_id.is_empty() {
                    embedded_call_ids.insert(call_id.clone());
                }
            }
        }
    }

    let mut settled: std::collections::HashMap<String, SettledTool> =
        std::collections::HashMap::new();
    let mut non_terminal_summaries: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for item in items.iter() {
        for block in &item.blocks {
            if let BlockPayload::Tool {
                call_id,
                name,
                summary,
                state,
                failure_code,
                output,
                questions,
                ..
            } = &block.payload
            {
                if call_id.is_empty() {
                    continue;
                }
                let useful_summary = summary
                    .as_deref()
                    .filter(|s| !crate::app_state::policy::is_generic_tool_summary(s, name))
                    .map(str::to_owned);
                if is_terminal_tool_state(*state) {
                    settled.insert(
                        call_id.clone(),
                        SettledTool {
                            state: *state,
                            failure_code: failure_code.clone(),
                            output: output.clone(),
                            summary: useful_summary,
                            questions: questions.clone(),
                        },
                    );
                } else if let Some(useful) = useful_summary {
                    non_terminal_summaries
                        .entry(call_id.clone())
                        .or_insert(useful);
                }
            }
        }
    }

    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if !settled.is_empty() {
        for item in items.iter() {
            for block in &item.blocks {
                if let BlockPayload::Tool {
                    call_id,
                    name,
                    state,
                    ..
                } = &block.payload
                {
                    if !is_terminal_tool_state(*state)
                        && settled.contains_key(call_id.as_str())
                        && !name.is_empty()
                        && name != "Tool"
                    {
                        names.entry(call_id.clone()).or_insert_with(|| name.clone());
                    }
                }
            }
        }
    }

    // Drop standalone Tool rows whose every call_id is either already embedded
    // in an Assistant message (regardless of terminal/non-terminal state) or
    // superseded by a settled result.
    items.retain(|item| {
        if item.role != ItemRole::Tool || item.blocks.is_empty() {
            return true;
        }
        let all_redundant = item.blocks.iter().all(|block| {
            matches!(
                &block.payload,
                BlockPayload::Tool { call_id, state, .. }
                    if (!call_id.is_empty() && embedded_call_ids.contains(call_id.as_str()))
                        || (!is_terminal_tool_state(*state) && settled.contains_key(call_id.as_str()))
            )
        });
        !all_redundant
    });

    if !non_terminal_summaries.is_empty() {
        for item in items.iter_mut() {
            if item.role != ItemRole::Assistant {
                continue;
            }
            for block in &mut item.blocks {
                if let BlockPayload::Tool {
                    call_id,
                    name,
                    summary,
                    ..
                } = &mut block.payload
                {
                    let needs_summary = summary
                        .as_deref()
                        .is_none_or(|s| crate::app_state::policy::is_generic_tool_summary(s, name));
                    if needs_summary {
                        if let Some(useful) = non_terminal_summaries.get(call_id.as_str()) {
                            *summary = Some(useful.clone());
                        }
                    }
                }
            }
        }
    }

    // Enforce global `call_id` uniqueness across Assistant items too (e.g. if a
    // live work-only assistant message and a later turn-aggregated assistant
    // message both carry the same `call_id`, keep only the latest occurrence).
    let mut seen_assistant_calls: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for item in items.iter_mut().rev() {
        if item.role != ItemRole::Assistant {
            continue;
        }
        item.blocks.retain(|block| {
            if let BlockPayload::Tool { call_id, .. } = &block.payload {
                if !call_id.is_empty() {
                    return seen_assistant_calls.insert(call_id.clone());
                }
            }
            true
        });
    }
    items.retain(|item| item.role != ItemRole::Assistant || !item.blocks.is_empty());

    if settled.is_empty() {
        bound_unconsumed_tool_outputs(items);
        coalesce_retry_notices(items);
        annotate_turn_durations(items);
        return;
    }

    // Propagate settled status onto any remaining embedded Tool blocks (e.g.
    // inside Assistant messages) and restore real tool names on generic results.
    for item in items.iter_mut() {
        for block in &mut item.blocks {
            if let BlockPayload::Tool {
                call_id,
                name,
                summary,
                state,
                failure_code,
                output,
                questions,
                ..
            } = &mut block.payload
            {
                if let Some(terminal) = settled.get(call_id.as_str()) {
                    if is_terminal_tool_state(*state) {
                        if name.is_empty() || name == "Tool" {
                            if let Some(real_name) = names.get(call_id.as_str()) {
                                *name = real_name.clone();
                            }
                        }
                    } else {
                        *state = terminal.state;
                        if failure_code.is_none() {
                            *failure_code = terminal.failure_code.clone();
                        }
                    }
                    // Question result rows may carry only the structured answer
                    // envelope; parse the complete result and merge it onto the
                    // prompt block's questions before bounding/replacing output.
                    let mut answers_parsed = false;
                    if !questions.is_empty() {
                        if let Some(raw) = terminal.output.as_deref() {
                            if let Some((formatted_summary, formatted_output, answers)) =
                                crate::app_state::policy::parse_question_answers_output(raw)
                            {
                                crate::app_state::policy::merge_question_answers(
                                    questions, &answers,
                                );
                                *output = formatted_output;
                                if let Some(formatted) = formatted_summary {
                                    if summary.as_deref().is_none_or(|s| {
                                        crate::app_state::policy::is_generic_tool_summary(s, name)
                                    }) {
                                        *summary = Some(formatted);
                                    }
                                }
                                answers_parsed = true;
                            }
                        }
                    }
                    if !answers_parsed && output.is_none() {
                        *output = terminal.output.clone();
                    }
                    if let Some(useful) = &terminal.summary {
                        if summary.as_deref().is_none_or(|s| {
                            crate::app_state::policy::is_generic_tool_summary(s, name)
                        }) {
                            *summary = Some(useful.clone());
                        }
                    }
                    crate::app_state::policy::merge_tool_questions(questions, &terminal.questions);
                }
            }
        }
    }
    bound_unconsumed_tool_outputs(items);
    coalesce_retry_notices(items);
    annotate_turn_durations(items);
}

fn is_retry_notice_category(category: &str) -> bool {
    category.eq_ignore_ascii_case("RETRY") || category.eq_ignore_ascii_case("NOTICE_CATEGORY_RETRY")
}

fn is_retry_notice_item(item: &TimelineItem) -> bool {
    item.role == ItemRole::Notice
        && item.blocks.len() == 1
        && matches!(
            &item.blocks[0].payload,
            BlockPayload::Notice { category, .. } if is_retry_notice_category(category)
        )
}

fn strip_retry_count_suffix(summary: &str) -> &str {
    if let Some(prefix) = summary.strip_suffix(')') {
        if let Some((base, digits)) = prefix.rsplit_once(" (") {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return base;
            }
        }
    }
    summary
}

fn format_retry_summary(summary: Option<&str>, count: u32) -> Option<String> {
    let base = summary.map(strip_retry_count_suffix)?;
    if count > 1 {
        Some(format!("{base} ({count})"))
    } else {
        Some(base.to_owned())
    }
}

/// Collapse consecutive retry notice rows into a single row keeping the first
/// item's identity and timestamp while advancing the state and attempt count.
///
/// The merge rule is associative so live one-by-one arrivals produce the exact
/// same collapsed row as a full history page reload.
fn coalesce_retry_notices(items: &mut Vec<TimelineItem>) {
    if items.len() < 2 {
        return;
    }
    let mut write = 0usize;
    for read in 0..items.len() {
        let should_merge = write > 0
            && is_retry_notice_item(&items[write - 1])
            && is_retry_notice_item(&items[read]);
        if !should_merge {
            if write != read {
                items.swap(write, read);
            }
            write += 1;
            continue;
        }
        let next = items[read].blocks[0].payload.clone();
        if let (
            BlockPayload::Notice {
                state: prev_state,
                summary: prev_summary,
                count: prev_count,
                ..
            },
            BlockPayload::Notice {
                state: next_state,
                summary: next_summary,
                count: next_count,
                ..
            },
        ) = (&mut items[write - 1].blocks[0].payload, next)
        {
            let prev_n = prev_count.unwrap_or(1);
            let next_n = next_count.unwrap_or(1);
            let merged_count = if prev_state.eq_ignore_ascii_case("SCHEDULED")
                && next_state.eq_ignore_ascii_case("STARTED")
            {
                prev_n.saturating_add(next_n.saturating_sub(1))
            } else if next_state.eq_ignore_ascii_case("CANCELLED") {
                prev_n
            } else {
                prev_n.saturating_add(next_n)
            };
            *prev_state = next_state;
            *prev_count = (merged_count > 1).then_some(merged_count);
            let chosen_summary = next_summary.as_deref().or(prev_summary.as_deref());
            *prev_summary = format_retry_summary(chosen_summary, merged_count);
        }
    }
    items.truncate(write);
}

/// A result row keeps the complete answer envelope so a prompt block can
/// consume it. If it was not consumed, bound the raw output for display now.
fn bound_unconsumed_tool_outputs(items: &mut [TimelineItem]) {
    for item in items.iter_mut() {
        for block in &mut item.blocks {
            if let BlockPayload::Tool {
                questions,
                output: Some(output),
                ..
            } = &mut block.payload
            {
                if questions.is_empty() {
                    *output = crate::app_state::policy::bounded_tool_output(output);
                }
            }
        }
    }
}

/// Annotate committed assistant items with elapsed turn duration (from the
/// preceding user message or earliest work step of that turn).
fn annotate_turn_durations(items: &mut [TimelineItem]) {
    let mut turn_start_ms: Option<i64> = None;
    for item in items.iter_mut() {
        item.turn_duration_ms = None;
        if item.state != ItemState::Committed || item.authored_at_unix_ms <= 0 {
            continue;
        }
        match item.role {
            ItemRole::User => {
                turn_start_ms = Some(item.authored_at_unix_ms);
            }
            ItemRole::Assistant => {
                if let Some(start) = turn_start_ms {
                    if item.authored_at_unix_ms > start {
                        item.turn_duration_ms = Some((item.authored_at_unix_ms - start) as u64);
                    }
                } else {
                    turn_start_ms = Some(item.authored_at_unix_ms);
                }
            }
            ItemRole::Tool => {
                if turn_start_ms.is_none() {
                    turn_start_ms = Some(item.authored_at_unix_ms);
                }
            }
            ItemRole::Notice | ItemRole::System => {}
        }
    }
}

/// Insert a committed item, deduplicating by message id.
///
/// Returns `true` when the item was newly inserted, `false` when an existing
/// item was replaced in place.
pub(crate) fn insert_committed(items: &mut Vec<TimelineItem>, item: TimelineItem) -> bool {
    if let Some(existing) = items.iter_mut().find(|entry| entry.item_id == item.item_id) {
        *existing = TimelineItem {
            client_id: existing.client_id.clone().filter(|id| item.item_id != *id),
            ..item
        };
        // A refreshed authoritative occurrence may carry a later (or earlier)
        // timestamp than the row it replaces (for example an optimistic row
        // promoted with the local send clock that now receives its Source
        // timestamp). Restore the timeline order so an in-place replacement can
        // never leave a committed row out of chronological position.
        resort(items);
        coalesce_tool_calls(items);
        return false;
    }
    items.push(item);
    resort(items);
    coalesce_tool_calls(items);
    true
}

/// Replace one optimistic item with the committed message that proves it.
///
/// Matching order: the committed `delivery_id` equals the optimistic client id,
/// then the first optimistic user item with identical text. Returns the
/// reconciled client id.
pub(crate) fn reconcile_optimistic(
    items: &mut [TimelineItem],
    committed: TimelineItem,
    delivery_id: Option<&str>,
) -> Option<String> {
    if committed.role != ItemRole::User {
        return None;
    }
    if items
        .iter()
        .any(|item| !is_optimistic(item) && item.item_id == committed.item_id)
    {
        return None;
    }
    let by_id = delivery_id.and_then(|delivery_id| {
        items
            .iter()
            .position(|item| is_optimistic(item) && item.client_id.as_deref() == Some(delivery_id))
    });
    let committed_has_attachments = committed
        .blocks
        .iter()
        .any(|block| matches!(block.payload, BlockPayload::Attachment { .. }));
    let position = by_id.or_else(|| match text_of(&committed) {
        Some(text) => items.iter().position(|item| {
            is_optimistic(item) && item.role == ItemRole::User && text_of(item) == Some(text)
        }),
        None if committed_has_attachments => items.iter().position(|item| {
            is_optimistic(item)
                && item.role == ItemRole::User
                && text_of(item).is_none()
                && item
                    .blocks
                    .iter()
                    .any(|block| matches!(block.payload, BlockPayload::Attachment { .. }))
        }),
        None => None,
    })?;
    let client_id = items[position].client_id.clone();
    let mut replacement = committed;
    replacement.client_id = None;
    items[position] = replacement;
    resort(items);
    Some(client_id.unwrap_or_default())
}

/// Authority of an empty history replacement.
///
/// A replacement page carries no cut/watermark, so committed live items that
/// raced with the page cannot be distinguished from stale rows. Authority is
/// therefore explicit: only an authoritative online complete empty replacement
/// clears the committed window; a cache or partial empty page preserves the
/// existing window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmptyReplacement {
    /// An authoritative online complete replacement: an empty page clears the
    /// committed range.
    Authoritative,
    /// A cache, partial or otherwise non-authoritative replacement: an empty
    /// page preserves the existing committed range.
    PreserveCommitted,
}

/// Replace the committed range with a fresh history page.
///
/// Committed live items at or after the page's newest timestamp survive when
/// absent from the page: a page is a bounded window, not an instruction to
/// forget messages received at or after its cut. An empty replacement clears
/// the committed range only when the caller supplies
/// [`EmptyReplacement::Authoritative`].
pub(crate) fn replace_history(
    items: &mut Vec<TimelineItem>,
    incoming: Vec<TimelineItem>,
    empty: EmptyReplacement,
) {
    let preserve_newer = !incoming.is_empty() || empty == EmptyReplacement::PreserveCommitted;
    let cutoff = incoming
        .iter()
        .map(|item| item.authored_at_unix_ms)
        .max()
        .unwrap_or(i64::MIN);
    let incoming_ids: std::collections::HashSet<&str> =
        incoming.iter().map(|item| item.item_id.as_str()).collect();
    let newer: Vec<TimelineItem> = if preserve_newer {
        items
            .iter()
            .filter(|item| {
                !is_optimistic(item)
                    && item.authored_at_unix_ms >= cutoff
                    && !incoming_ids.contains(item.item_id.as_str())
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let optimistic: Vec<TimelineItem> = items.drain(..).filter(is_optimistic).collect();
    items.extend(incoming);
    items.extend(newer);
    items.extend(optimistic);
    resort(items);
    coalesce_tool_calls(items);
}

/// Merge a fresh tail page into an already-loaded online timeline when the two
/// share at least one committed `item_id`. Older items before the overlap are
/// preserved intact so reconnects or mid-turn refreshes never evict the current
/// turn or previously loaded history behind "Load earlier".
pub(crate) fn merge_tail_history(items: &mut Vec<TimelineItem>, incoming: Vec<TimelineItem>) {
    if incoming.is_empty() {
        return;
    }
    let incoming_ids: std::collections::HashSet<&str> =
        incoming.iter().map(|item| item.item_id.as_str()).collect();
    if let Some(first_overlap) = items
        .iter()
        .position(|item| !is_optimistic(item) && incoming_ids.contains(item.item_id.as_str()))
    {
        // Preserve already-loaded older history before `first_overlap`, the
        // optimistic submissions, and any live item that committed after the
        // Host captured this page. The page cannot prove such an item stale, so
        // the tail merge keeps it exactly like a full `Replacement` does;
        // otherwise the latest live turn silently disappears. Live work-only
        // intermediates subsumed into a turn-aggregated history row are older
        // than the page's newest row and are still swept away.
        let cutoff = incoming
            .iter()
            .map(|item| item.authored_at_unix_ms)
            .max()
            .unwrap_or(i64::MIN);
        let tail = items.split_off(first_overlap);
        let preserved: Vec<TimelineItem> = tail
            .into_iter()
            .filter(|item| {
                is_optimistic(item)
                    || (!incoming_ids.contains(item.item_id.as_str())
                        && item.authored_at_unix_ms >= cutoff)
            })
            .collect();
        items.extend(incoming);
        // Preserved live rows follow the authoritative page rows so an equal
        // timestamp orders exactly like a full `Replacement`.
        items.extend(preserved);
    } else {
        items.retain(|item| is_optimistic(item) || !incoming_ids.contains(item.item_id.as_str()));
        items.extend(incoming);
    }
    resort(items);
    coalesce_tool_calls(items);
}

/// Return true when `incoming` shares at least one committed `item_id` with
/// `existing`, proving continuity for a tail merge.
pub(crate) fn has_committed_overlap(existing: &[TimelineItem], incoming: &[TimelineItem]) -> bool {
    let incoming_ids: std::collections::HashSet<&str> =
        incoming.iter().map(|item| item.item_id.as_str()).collect();
    if incoming_ids.is_empty() {
        return false;
    }
    existing
        .iter()
        .any(|item| !is_optimistic(item) && incoming_ids.contains(item.item_id.as_str()))
}

/// Prepend older history messages, skipping identities already present.
pub(crate) fn prepend_history(items: &mut Vec<TimelineItem>, incoming: Vec<TimelineItem>) {
    let mut older: Vec<TimelineItem> = incoming
        .into_iter()
        .filter(|item| !items.iter().any(|entry| entry.item_id == item.item_id))
        .collect();
    older.append(items);
    *items = older;
    resort(items);
    coalesce_tool_calls(items);
}

/// Return true when the committed timeline already owns `call_id`.
pub(crate) fn has_committed_tool(items: &[TimelineItem], call_id: &str) -> bool {
    if call_id.is_empty() {
        return false;
    }
    items.iter().any(|item| {
        item.blocks.iter().any(|block| match &block.payload {
            BlockPayload::Tool { call_id: id, .. } => id == call_id,
            _ => false,
        })
    })
}

fn recompute_active_tool_label(preview: &mut LivePreview) {
    preview.active_tool_label = preview
        .tools
        .iter()
        .rev()
        .find(|tool| {
            matches!(
                tool.state,
                crate::app_state::snapshot::ToolRunState::Running
                    | crate::app_state::snapshot::ToolRunState::Preparing
            )
        })
        .and_then(|tool| {
            tool.summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!tool.name.trim().is_empty()).then_some(tool.name.as_str()))
                .map(str::to_owned)
        });
}

/// Apply one preview frame to the live preview.
///
/// Returns `true` when the preview changed. A frame for a new attempt resets
/// the preview; an empty frame for the current attempt is a no-op.
pub(crate) fn apply_preview(preview: &mut LivePreview, update: &ViewUpdate) -> bool {
    match update {
        ViewUpdate::Preview {
            attempt,
            block_id,
            kind,
            text,
            replace,
            incomplete,
        } => {
            if preview.attempt_id.as_deref() != Some(attempt.attempt_id.as_str()) {
                preview.attempt_id = Some(attempt.attempt_id.clone());
                preview.blocks.clear();
                preview.tools.clear();
                preview.incomplete = false;
            }
            let kind = match kind {
                crate::conversation::BlockKind::Reasoning => PreviewKind::Reasoning,
                _ => PreviewKind::Text,
            };
            if let Some(block) = preview
                .blocks
                .iter_mut()
                .find(|block| block.block_id == *block_id && block.kind == kind)
            {
                if *replace {
                    block.text = text.clone();
                } else {
                    block.text.push_str(text);
                }
                block.incomplete = *incomplete;
            } else {
                preview.blocks.push(PreviewBlock {
                    block_id: block_id.clone(),
                    kind,
                    text: text.clone(),
                    incomplete: *incomplete,
                });
            }
            preview.incomplete |= *incomplete;
            true
        }
        ViewUpdate::ToolActivity(activity) => {
            // Tool deltas carry the attempt that produced them. A tool from a
            // new attempt must start a fresh preview; otherwise the attempt's
            // first text frame resets the preview and silently drops the tool.
            if let Some(attempt) = &activity.attempt {
                if preview.attempt_id.as_deref() != Some(attempt.attempt_id.as_str()) {
                    preview.attempt_id = Some(attempt.attempt_id.clone());
                    preview.blocks.clear();
                    preview.tools.clear();
                    preview.incomplete = false;
                    preview.active_tool_label = None;
                }
            }
            let view = ToolView {
                call_id: activity.id.call_id.clone(),
                name: activity.name.clone(),
                summary: normalize_tool_summary(activity.summary.as_deref(), &activity.name),
                state: tool_state(activity),
                progress: activity.progress.clone(),
                failure_code: activity.failure_code.clone(),
            };
            match preview
                .tools
                .iter_mut()
                .find(|tool| tool.call_id == view.call_id)
            {
                Some(existing) => *existing = view,
                None => preview.tools.push(view),
            }
            recompute_active_tool_label(preview);
            true
        }
        ViewUpdate::Message {
            message, origin, ..
        } => {
            if message.role == MessageRole::Assistant
                && origin.as_ref().is_none_or(|origin| {
                    preview.attempt_id.as_deref() == Some(origin.attempt_id.as_str())
                })
            {
                preview.blocks.clear();
                preview.tools.clear();
                preview.incomplete = false;
                preview.active_tool_label = None;
                // The committed message owns the streamed content now. Clear
                // the finished attempt identity too, so a later turn-end
                // outcome for another attempt is not mistaken for a stale end
                // of a still-previewing attempt.
                preview.attempt_id = None;
                true
            } else {
                let committed_call_ids: std::collections::HashSet<&str> = message
                    .blocks
                    .iter()
                    .filter_map(|block| match block.content.as_ref()? {
                        crate::conversation::content_block::Content::ToolActivity(activity)
                            if !activity.id.call_id.is_empty() =>
                        {
                            Some(activity.id.call_id.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                if committed_call_ids.is_empty() {
                    return false;
                }
                let before = preview.tools.len();
                preview
                    .tools
                    .retain(|tool| !committed_call_ids.contains(tool.call_id.as_str()));
                if preview.tools.len() != before {
                    recompute_active_tool_label(preview);
                    true
                } else {
                    false
                }
            }
        }
        ViewUpdate::AttemptEnded { attempt, outcome } => {
            if preview.attempt_id.as_deref() != Some(attempt.attempt_id.as_str()) {
                return false;
            }
            if *outcome == AttemptOutcome::Committed {
                preview.blocks.clear();
                preview.tools.clear();
            } else {
                for block in &mut preview.blocks {
                    block.incomplete = true;
                }
                preview.incomplete = true;
            }
            true
        }
        ViewUpdate::Reset => {
            let changed = !preview.is_empty();
            preview.blocks.clear();
            preview.tools.clear();
            preview.attempt_id = None;
            preview.incomplete = false;
            changed
        }
        ViewUpdate::State(_) => false,
    }
}

/// One preview block streamed by a delta, resolved from its raw kind.
pub(crate) fn preview_kind(kind: crate::conversation::BlockKind) -> PreviewKind {
    match kind {
        crate::conversation::BlockKind::Reasoning => PreviewKind::Reasoning,
        _ => PreviewKind::Text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::snapshot::{ItemRole, ItemState, PreviewKind, ToolRunState};
    use crate::conversation::{content_block, ContentBlock, MessageRole};

    fn message(id: &str, text: &str, at: i64) -> ConversationMessage {
        ConversationMessage {
            message_id: id.into(),
            role: MessageRole::Assistant,
            blocks: vec![ContentBlock {
                block_id: format!("{id}:b"),
                content: Some(content_block::Content::Text(content_block::TextContent {
                    text: text.into(),
                })),
            }],
            authored_at_unix_ms: at,
            delivery_id: None,
        }
    }

    fn committed(id: &str, text: &str, at: i64) -> TimelineItem {
        item_from_message(&message(id, text, at), None)
    }

    fn attempt(id: &str) -> AttemptRef {
        AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: id.into(),
        }
    }

    fn preview_frame(id: &str, block: &str, text: &str, replace: bool) -> ViewUpdate {
        ViewUpdate::Preview {
            attempt: attempt(id),
            block_id: block.into(),
            kind: crate::conversation::BlockKind::Text,
            text: text.into(),
            replace,
            incomplete: false,
        }
    }

    #[test]
    fn committed_items_are_inserted_in_authoritative_order() {
        let mut items = vec![committed("b", "second", 20)];
        assert!(insert_committed(&mut items, committed("a", "first", 10)));
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let mut refreshed = committed("b", "updated", 20);
        refreshed.blocks.push(TimelineBlock {
            block_id: "extra".into(),
            streaming: false,
            payload: BlockPayload::Text {
                text: "more".into(),
            },
        });
        assert!(!insert_committed(&mut items, refreshed));
        assert_eq!(items[1].blocks.len(), 2);
    }

    #[test]
    fn optimistic_items_stay_after_committed_ones() {
        let mut items = vec![optimistic_user_item("local-1", "hello", 1)];
        insert_committed(&mut items, committed("a", "older", 100));
        assert_eq!(items[0].item_id, "a");
        assert_eq!(items[1].item_id, "local-1");
        assert_eq!(items[1].state, ItemState::Pending);
    }

    #[test]
    fn a_refreshed_committed_item_moves_to_its_authoritative_position() {
        let mut items = vec![committed("a", "first", 10), committed("b", "second", 20)];
        // The optimistic bubble was promoted with the local send clock; its
        // authoritative Source timestamp lands after `b`.
        assert!(!insert_committed(&mut items, committed("a", "first", 30)));
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"],
            "a refreshed timestamp must restore the timeline's chronological order"
        );
    }

    #[test]
    fn optimistic_items_reconcile_by_delivery_id_then_text() {
        let user_committed = |id: &str, text: &str, at: i64| {
            let mut msg = message(id, text, at);
            msg.role = MessageRole::User;
            item_from_message(&msg, None)
        };
        let mut items = vec![
            optimistic_user_item("local-1", "first", 1),
            optimistic_user_item("local-2", "second", 2),
        ];
        let matched = reconcile_optimistic(&mut items, user_committed("m2", "second", 10), None);
        assert_eq!(matched.as_deref(), Some("local-2"));
        assert_eq!(items[0].item_id, "m2");
        assert_eq!(items[0].state, ItemState::Committed);
        assert_eq!(items[0].client_id, None);
        assert_eq!(items[1].item_id, "local-1");

        let mut items = vec![optimistic_user_item("local-1", "first", 1)];
        let matched =
            reconcile_optimistic(&mut items, user_committed("m1", "first", 20), Some("other"));
        assert_eq!(matched.as_deref(), Some("local-1"));

        let mut items = vec![optimistic_user_item("local-9", "first", 1)];
        let matched = reconcile_optimistic(
            &mut items,
            user_committed("m1", "first", 20),
            Some("local-9"),
        );
        assert_eq!(matched.as_deref(), Some("local-9"));
        assert_eq!(items[0].item_id, "m1");
    }

    #[test]
    fn reconciliation_without_a_match_leaves_optimistic_items_alone() {
        let mut items = vec![optimistic_user_item("local-1", "first", 1)];
        assert_eq!(
            reconcile_optimistic(&mut items, committed("m1", "other", 20), None),
            None
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "local-1");
    }

    #[test]
    fn non_user_committed_message_does_not_reconcile_optimistic_user_item() {
        let mut items = vec![optimistic_user_item("local-1", "ok", 1)];
        let assistant_echo = committed("m-assistant", "ok", 20);
        assert_eq!(assistant_echo.role, ItemRole::Assistant);
        assert_eq!(reconcile_optimistic(&mut items, assistant_echo, None), None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "local-1");
        assert_eq!(items[0].role, ItemRole::User);
        assert_eq!(items[0].state, ItemState::Pending);
    }

    #[test]
    fn reconciling_later_optimistic_item_keeps_committed_items_before_optimistic_ones() {
        let mut items = vec![
            optimistic_user_item("local-1", "first", 10),
            optimistic_user_item("local-2", "second", 20),
        ];
        let mut user_msg = message("m2", "second", 15);
        user_msg.role = MessageRole::User;
        let matched = reconcile_optimistic(&mut items, item_from_message(&user_msg, None), None);
        assert_eq!(matched.as_deref(), Some("local-2"));
        assert_eq!(items[0].item_id, "m2");
        assert_eq!(items[0].state, ItemState::Committed);
        assert_eq!(items[1].item_id, "local-1");
        assert_eq!(items[1].state, ItemState::Pending);
    }

    #[test]
    fn history_replacement_keeps_newer_live_items_and_optimistic_submissions() {
        let mut items = vec![
            committed("old", "old", 10),
            committed("live", "live", 50),
            optimistic_user_item("local-1", "pending", 60),
        ];
        replace_history(
            &mut items,
            vec![committed("h1", "h1", 20), committed("h2", "h2", 30)],
            EmptyReplacement::PreserveCommitted,
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["h1", "h2", "live", "local-1"]
        );
    }

    #[test]
    fn tail_merge_keeps_newer_live_items_not_in_the_page() {
        // A live message can commit after the Host captured an overlapping tail
        // page; the page cannot prove that message stale. A tail merge must keep
        // it exactly like a full `Replacement` does, otherwise the latest turn
        // disappears from the transcript.
        let mut items = vec![
            committed("old", "old", 10),
            committed("h2", "h2", 30),
            committed("live", "live", 50),
            optimistic_user_item("local-1", "pending", 60),
        ];
        merge_tail_history(&mut items, vec![committed("h2", "h2-fresh", 30)]);
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["old", "h2", "live", "local-1"],
            "a live message newer than the page must survive the tail merge"
        );
        assert_eq!(text_of(&items[1]), Some("h2-fresh"));
    }

    #[test]
    fn tail_merge_keeps_equal_timestamp_live_items_not_in_the_page() {
        let mut items = vec![
            committed("h2", "stale-copy", 30),
            committed("live-same-ms", "arrived at the same millisecond", 30),
        ];
        merge_tail_history(&mut items, vec![committed("h2", "h2-fresh", 30)]);
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["h2", "live-same-ms"],
            "the tail merge must keep a live item at the page's newest timestamp"
        );
        assert_eq!(text_of(&items[0]), Some("h2-fresh"));
    }

    #[test]
    fn tail_merge_still_sweeps_intermediates_subsumed_by_an_aggregate() {
        // A work-only live assistant row older than the aggregated turn page row
        // is not a newer live item; the page replaces it.
        let mut items = vec![
            committed("u1", "question", 10),
            committed("a1", "step-1", 20),
            committed("work-only", "step-2 in progress", 25),
            committed("turn-agg", "step-1 + step-2", 40),
        ];
        merge_tail_history(
            &mut items,
            vec![
                committed("a1", "step-1", 20),
                committed("turn-agg", "step-1 + step-2", 40),
            ],
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["u1", "a1", "turn-agg"],
            "the aggregated turn row must still subsume the older live intermediate"
        );
    }

    #[test]
    fn history_replacement_keeps_equal_timestamp_live_items_not_in_page() {
        let mut items = vec![
            committed("old", "old", 10),
            committed("h2", "stale-copy", 30),
            committed("live-same-ms", "arrived at the same millisecond", 30),
        ];
        replace_history(
            &mut items,
            vec![committed("h1", "h1", 20), committed("h2", "h2-fresh", 30)],
            EmptyReplacement::PreserveCommitted,
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["h1", "h2", "live-same-ms"]
        );
        assert_eq!(text_of(&items[1]), Some("h2-fresh"));
    }

    #[test]
    fn empty_history_replacement_clears_the_previous_window() {
        let mut items = vec![
            committed("old", "old", 10),
            optimistic_user_item("local-1", "pending", 20),
        ];
        replace_history(&mut items, Vec::new(), EmptyReplacement::Authoritative);
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["local-1"],
            "an empty authoritative page must not preserve the stale committed window"
        );
    }

    #[test]
    fn non_authoritative_empty_history_replacement_preserves_the_window() {
        let mut items = vec![
            committed("old", "old", 10),
            optimistic_user_item("local-1", "pending", 20),
        ];
        replace_history(&mut items, Vec::new(), EmptyReplacement::PreserveCommitted);
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["old", "local-1"],
            "a cache or partial empty page must not clear committed rows"
        );
    }

    #[test]
    fn newer_pages_prepend_without_duplicating() {
        let mut items = vec![committed("h2", "h2", 20)];
        prepend_history(
            &mut items,
            vec![committed("h1", "h1", 10), committed("h2", "h2", 20)],
        );
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["h1", "h2"]
        );
    }

    #[test]
    fn preview_accumulates_appends_and_replaces() {
        let mut preview = LivePreview::default();
        assert!(apply_preview(
            &mut preview,
            &preview_frame("a1", "b1", "Hel", false)
        ));
        assert!(apply_preview(
            &mut preview,
            &preview_frame("a1", "b1", "lo", false)
        ));
        assert_eq!(preview.blocks[0].text, "Hello");
        assert_eq!(preview.blocks[0].kind, PreviewKind::Text);
        assert!(apply_preview(
            &mut preview,
            &preview_frame("a1", "b1", "Hello!", true)
        ));
        assert_eq!(preview.blocks[0].text, "Hello!");
        assert_eq!(preview.attempt_id.as_deref(), Some("a1"));
    }

    #[test]
    fn a_new_attempt_resets_the_preview() {
        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "first", false));
        apply_preview(&mut preview, &preview_frame("a2", "b2", "second", false));
        assert_eq!(preview.attempt_id.as_deref(), Some("a2"));
        assert_eq!(preview.blocks.len(), 1);
        assert_eq!(preview.blocks[0].block_id, "b2");
    }

    #[test]
    fn reasoning_and_text_blocks_stay_distinct() {
        let mut preview = LivePreview::default();
        apply_preview(
            &mut preview,
            &ViewUpdate::Preview {
                attempt: attempt("a1"),
                block_id: "r1".into(),
                kind: crate::conversation::BlockKind::Reasoning,
                text: "think".into(),
                replace: false,
                incomplete: false,
            },
        );
        apply_preview(&mut preview, &preview_frame("a1", "t1", "answer", false));
        assert_eq!(preview.blocks.len(), 2);
        assert_eq!(preview.blocks[0].kind, PreviewKind::Reasoning);
        assert_eq!(preview.blocks[1].kind, PreviewKind::Text);
    }

    #[test]
    fn attempt_end_clears_or_marks_the_preview() {
        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "partial", false));
        apply_preview(
            &mut preview,
            &ViewUpdate::AttemptEnded {
                attempt: attempt("a1"),
                outcome: AttemptOutcome::Abandoned,
            },
        );
        assert_eq!(preview.blocks.len(), 1);
        assert!(preview.blocks[0].incomplete);
        assert!(preview.incomplete);
        apply_preview(
            &mut preview,
            &ViewUpdate::AttemptEnded {
                attempt: attempt("a1"),
                outcome: AttemptOutcome::Committed,
            },
        );
        assert!(preview.blocks.is_empty());
    }

    #[test]
    fn attempt_end_for_another_attempt_is_ignored() {
        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "partial", false));
        assert!(!apply_preview(
            &mut preview,
            &ViewUpdate::AttemptEnded {
                attempt: attempt("other"),
                outcome: AttemptOutcome::Committed,
            }
        ));
        assert_eq!(preview.blocks.len(), 1);
    }

    #[test]
    fn committed_message_and_reset_clear_the_preview() {
        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "partial", false));
        apply_preview(
            &mut preview,
            &ViewUpdate::Message {
                message: message("m1", "final", 10),
                origin: Some(attempt("a1")),
                preview_prefix: None,
            },
        );
        assert!(preview.blocks.is_empty());
        assert_eq!(
            preview.attempt_id, None,
            "a committed message clears the finished attempt identity"
        );

        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "partial", false));
        assert!(apply_preview(&mut preview, &ViewUpdate::Reset));
        assert!(preview.is_empty());
        assert!(!apply_preview(&mut preview, &ViewUpdate::Reset));
    }

    #[test]
    fn tool_activity_updates_merge_by_call_id() {
        use crate::conversation::{ToolActivity, ToolActivityId, ToolStage, ToolState};
        let mut preview = LivePreview::default();
        let activity = |state: ToolState| ToolActivity {
            id: ToolActivityId {
                call_id: "call-1".into(),
            },
            name: "read".into(),
            summary: Some("file".into()),
            order: 1,
            state,
            stages: vec![ToolStage::Execution],
            progress: None,
            failure_code: None,
            result: vec![],
            outcome: crate::conversation::ToolOutcome::Unspecified,
            attempt: None,
            call_missing: false,
            questions: Vec::new(),
        };
        apply_preview(
            &mut preview,
            &ViewUpdate::ToolActivity(activity(ToolState::Running)),
        );
        apply_preview(
            &mut preview,
            &ViewUpdate::ToolActivity(activity(ToolState::Succeeded)),
        );
        assert_eq!(preview.tools.len(), 1);
        assert_eq!(preview.tools[0].state, ToolRunState::Succeeded);
    }

    #[test]
    fn a_tool_from_the_next_attempt_starts_a_fresh_preview() {
        use crate::conversation::{ToolActivity, ToolActivityId, ToolStage, ToolState};
        let mut preview = LivePreview::default();
        apply_preview(&mut preview, &preview_frame("a1", "b1", "old", false));
        apply_preview(
            &mut preview,
            &ViewUpdate::AttemptEnded {
                attempt: attempt("a1"),
                outcome: AttemptOutcome::Committed,
            },
        );
        let activity = ToolActivity {
            id: ToolActivityId {
                call_id: "call-2".into(),
            },
            name: "read".into(),
            summary: None,
            order: 1,
            state: ToolState::Running,
            stages: vec![ToolStage::Execution],
            progress: None,
            failure_code: None,
            result: vec![],
            outcome: crate::conversation::ToolOutcome::Unspecified,
            attempt: Some(attempt("a2")),
            call_missing: false,
            questions: Vec::new(),
        };
        assert!(apply_preview(
            &mut preview,
            &ViewUpdate::ToolActivity(activity)
        ));
        assert_eq!(preview.attempt_id.as_deref(), Some("a2"));
        assert_eq!(preview.tools.len(), 1);

        // The first text frame of the same attempt must not clear its tools.
        apply_preview(&mut preview, &preview_frame("a2", "b2", "new", false));
        assert_eq!(preview.attempt_id.as_deref(), Some("a2"));
        assert_eq!(preview.tools.len(), 1);
    }

    #[test]
    fn message_conversion_keeps_roles_blocks_and_attempt_identity() {
        let mut message = message("m1", "hello", 42);
        message.role = MessageRole::User;
        let item = item_from_message(&message, Some(&attempt("a1")));
        assert_eq!(item.role, ItemRole::User);
        assert_eq!(item.state, ItemState::Committed);
        assert_eq!(item.authored_at_unix_ms, 42);
        assert_eq!(item.attempt_id.as_deref(), Some("a1"));
        assert_eq!(
            preview_kind(crate::conversation::BlockKind::Reasoning),
            PreviewKind::Reasoning
        );
    }

    #[test]
    fn notice_and_attachment_blocks_project_without_transport_types() {
        use crate::conversation::{NoticeCategory, NoticeState};
        let notice = ConversationMessage {
            message_id: "n1".into(),
            role: MessageRole::Notice,
            blocks: vec![
                ContentBlock {
                    block_id: "b1".into(),
                    content: Some(content_block::Content::Notice(
                        content_block::NoticeContent {
                            category: NoticeCategory::Retry,
                            state: NoticeState::Completed,
                            summary: Some("retried".into()),
                        },
                    )),
                },
                ContentBlock {
                    block_id: "b2".into(),
                    content: Some(content_block::Content::Attachment(
                        content_block::AttachmentContent {
                            media_type: "image/png".into(),
                            name: "image.png".into(),
                            size: 12,
                            available: true,
                            attachment_ref: "ref".into(),
                            cache_key: String::new(),
                            width: 0,
                            height: 0,
                        },
                    )),
                },
            ],
            authored_at_unix_ms: 1,
            delivery_id: None,
        };
        let item = item_from_message(&notice, None);
        assert_eq!(item.role, ItemRole::Notice);
        assert!(matches!(
            item.blocks[0].payload,
            BlockPayload::Notice { ref summary, .. } if summary.as_deref() == Some("retried")
        ));
        assert!(matches!(
            item.blocks[1].payload,
            BlockPayload::Attachment { ref name, size: 12, .. } if name == "image.png"
        ));
    }

    fn classified_message(
        id: &str,
        role: MessageRole,
        blocks: Vec<content_block::Content>,
    ) -> ConversationMessage {
        ConversationMessage {
            message_id: id.into(),
            role,
            blocks: blocks
                .into_iter()
                .enumerate()
                .map(|(index, content)| ContentBlock {
                    block_id: format!("{id}:{index}"),
                    content: Some(content),
                })
                .collect(),
            authored_at_unix_ms: 1,
            delivery_id: None,
        }
    }

    fn reasoning_content(text: &str) -> content_block::Content {
        content_block::Content::Reasoning(content_block::ReasoningContent { text: text.into() })
    }

    fn text_content(text: &str) -> content_block::Content {
        content_block::Content::Text(content_block::TextContent { text: text.into() })
    }

    fn tool_content(name: &str) -> content_block::Content {
        content_block::Content::ToolActivity(crate::conversation::ToolActivity {
            id: crate::conversation::ToolActivityId {
                call_id: format!("call-{name}"),
            },
            name: name.into(),
            summary: None,
            order: 1,
            state: crate::conversation::ToolState::Succeeded,
            stages: vec![crate::conversation::ToolStage::Settlement],
            progress: None,
            failure_code: None,
            result: vec![],
            outcome: crate::conversation::ToolOutcome::Succeeded,
            attempt: None,
            call_missing: false,
            questions: Vec::new(),
        })
    }

    fn attachment_content(name: &str) -> content_block::Content {
        content_block::Content::Attachment(content_block::AttachmentContent {
            media_type: "application/pdf".into(),
            name: name.into(),
            size: 12,
            available: true,
            attachment_ref: "att-1".into(),
            cache_key: String::new(),
            width: 0,
            height: 0,
        })
    }

    /// The work-only marker is the single cross-platform classification rule.
    /// Every role/block combination that shells used to classify themselves is
    /// pinned here, including the ones that must stay visible rows.
    #[test]
    fn work_only_marker_matches_the_shared_classification_rule() {
        use crate::conversation::{NoticeCategory, NoticeState};

        let assistant = |blocks: Vec<content_block::Content>| {
            item_from_message(
                &classified_message("m", MessageRole::Assistant, blocks),
                None,
            )
        };
        let notice = item_from_message(
            &classified_message(
                "notice",
                MessageRole::Notice,
                vec![content_block::Content::Notice(
                    content_block::NoticeContent {
                        category: NoticeCategory::Retry,
                        state: NoticeState::Completed,
                        summary: Some("retried".into()),
                    },
                )],
            ),
            None,
        );
        let cases: Vec<(&str, TimelineItem, bool)> = vec![
            (
                "assistant with only reasoning blocks",
                assistant(vec![reasoning_content("checking")]),
                true,
            ),
            (
                "assistant with only tool blocks",
                assistant(vec![tool_content("bash")]),
                true,
            ),
            (
                "assistant with reasoning and tool blocks",
                assistant(vec![reasoning_content("checking"), tool_content("bash")]),
                true,
            ),
            (
                "assistant with text only",
                assistant(vec![text_content("done")]),
                false,
            ),
            (
                "assistant with text and tool blocks",
                assistant(vec![text_content("done"), tool_content("bash")]),
                false,
            ),
            (
                "assistant with an attachment block",
                assistant(vec![attachment_content("report.pdf")]),
                false,
            ),
            ("assistant with no blocks", assistant(Vec::new()), false),
            (
                "user text",
                item_from_message(
                    &classified_message("u", MessageRole::User, vec![text_content("hi")]),
                    None,
                ),
                false,
            ),
            (
                "tool row",
                item_from_message(
                    &classified_message("t", MessageRole::Tool, vec![tool_content("bash")]),
                    None,
                ),
                true,
            ),
            (
                "tool row with no blocks",
                item_from_message(
                    &classified_message("t-empty", MessageRole::Tool, Vec::new()),
                    None,
                ),
                true,
            ),
            ("notice row", notice, false),
            (
                "optimistic user item",
                optimistic_user_item("local-1", "pending", 1),
                false,
            ),
        ];

        for (label, item, expected) in cases {
            assert_eq!(item.is_work_only, expected, "{label}");
            assert_eq!(item.classify_work_only(), expected, "{label}");
        }
    }

    #[test]
    fn work_only_marker_is_kept_when_a_duplicate_message_is_replaced() {
        let mut items = Vec::new();
        let text = classified_message("m", MessageRole::Assistant, vec![text_content("done")]);
        insert_committed(&mut items, item_from_message(&text, None));
        assert!(!items[0].is_work_only);

        let work_only = classified_message(
            "m",
            MessageRole::Assistant,
            vec![reasoning_content("checking"), tool_content("bash")],
        );
        insert_committed(&mut items, item_from_message(&work_only, None));
        assert_eq!(items.len(), 1);
        assert!(items[0].is_work_only);
    }

    #[test]
    fn work_only_marker_is_additive_on_the_json_contract() {
        let item = item_from_message(&message("m1", "hello", 1), None);
        let value: serde_json::Value = serde_json::to_value(&item).expect("serialize");
        assert_eq!(value["is_work_only"], serde_json::json!(false));

        // A document written before the marker existed stays readable and
        // degrades to the safe visible-row default.
        let mut legacy = value.as_object().expect("object").clone();
        legacy.remove("is_work_only");
        let parsed: TimelineItem =
            serde_json::from_value(serde_json::Value::Object(legacy)).expect("legacy document");
        assert!(!parsed.is_work_only);
    }

    #[test]
    fn coalesce_tool_calls_drops_non_terminal_standalone_row_embedded_in_assistant() {
        let mut items = Vec::new();
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "assistant-1".into(),
                role: ItemRole::Assistant,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b1".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-approval".into(),
                        name: "bash".into(),
                        summary: Some("echo demo".into()),
                        state: ToolRunState::Preparing,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 100,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-call-1".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b2".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-approval".into(),
                        name: "bash".into(),
                        summary: Some("echo demo".into()),
                        state: ToolRunState::Preparing,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 105,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].item_id, "assistant-1");
    }

    #[test]
    fn coalesce_tool_calls_folds_settled_results_and_restores_tool_name() {
        let mut items = Vec::new();
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-call-1".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b1".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "c1".into(),
                        name: "ask_user_question".into(),
                        summary: Some("ask_user_question".into()),
                        state: ToolRunState::Preparing,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 10,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "assistant-1".into(),
                role: ItemRole::Assistant,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b2".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "c2".into(),
                        name: "shell".into(),
                        summary: None,
                        state: ToolRunState::Running,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 15,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-result-1".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b3".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "c1".into(),
                        name: "Tool".into(),
                        summary: Some("Tool completed".into()),
                        state: ToolRunState::Succeeded,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 20,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-result-2".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b4".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "c2".into(),
                        name: "Tool".into(),
                        summary: Some("Tool failed".into()),
                        state: ToolRunState::Failed,
                        progress: None,
                        failure_code: Some("tool_error".into()),
                        output: Some("exit status 1".into()),
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 25,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );

        assert!(!items.iter().any(|item| item.item_id == "tool-call-1"));
        let result_1 = items
            .iter()
            .find(|item| item.item_id == "tool-result-1")
            .unwrap();
        assert!(matches!(
            result_1.blocks[0].payload,
            BlockPayload::Tool {
                ref name,
                state: ToolRunState::Succeeded,
                ..
            } if name == "ask_user_question"
        ));
        let assistant = items
            .iter()
            .find(|item| item.item_id == "assistant-1")
            .unwrap();
        assert!(matches!(
            assistant.blocks[0].payload,
            BlockPayload::Tool {
                state: ToolRunState::Failed,
                ref failure_code,
                ..
            } if failure_code.as_deref() == Some("tool_error")
        ));
    }

    #[test]
    fn context_and_retry_notices_remain_visible_in_timeline() {
        let make_notice = |id: &str, category: &str, summary: &str, ts: i64| TimelineItem {
            item_id: id.into(),
            role: ItemRole::Notice,
            state: ItemState::Committed,
            blocks: vec![TimelineBlock {
                block_id: format!("{id}:b"),
                streaming: false,
                payload: BlockPayload::Notice {
                    category: category.into(),
                    state: "completed".into(),
                    summary: Some(summary.into()),
                    count: None,
                },
            }],
            authored_at_unix_ms: ts,
            attempt_id: None,
            client_id: None,
            operation_id: None,
            turn_duration_ms: None,
            is_work_only: false,
        };

        let mut items = Vec::new();
        assert!(insert_committed(
            &mut items,
            make_notice("n-warning", "NOTICE_CATEGORY_CONTEXT", "Codex warning", 10)
        ));
        assert!(insert_committed(
            &mut items,
            make_notice(
                "n-goal",
                "NOTICE_CATEGORY_CONTEXT",
                "Goal context updated",
                20
            )
        ));
        assert!(insert_committed(
            &mut items,
            make_notice("n-retry", "retry", "Retrying request", 30)
        ));
        assert_eq!(items.len(), 3);

        replace_history(
            &mut items,
            vec![
                make_notice("n-warning", "NOTICE_CATEGORY_CONTEXT", "Codex warning", 10),
                make_notice("n-compact", "context", "Compaction checkpoint updated", 20),
            ],
            EmptyReplacement::PreserveCommitted,
        );
        assert!(items.iter().any(|item| item.item_id == "n-warning"));
        assert!(items.iter().any(|item| item.item_id == "n-compact"));

        prepend_history(
            &mut items,
            vec![make_notice("n-old-retry", "retry", "Retrying request", 2)],
        );
        assert!(items.iter().any(|item| item.item_id == "n-old-retry"));
    }

    #[test]
    fn question_tool_answers_format_into_readable_summary_and_lines() {
        let raw = r#"{"answers":[{"id":"round2-single","selected":["红色"]},{"id":"round2-multi","selected":[]}]}"#;
        let (summary, output) =
            crate::app_state::policy::format_question_answers_output(raw).expect("formatted");
        assert_eq!(summary.as_deref(), Some("红色"));
        assert_eq!(output, None);

        let multi_raw = r#"{"answers":[{"id":"q1","selected":["Option A"]},{"id":"q2","selected":["Option B"],"custom":"extra"}]}"#;
        let (multi_summary, multi_output) =
            crate::app_state::policy::format_question_answers_output(multi_raw).expect("formatted");
        assert_eq!(multi_summary.as_deref(), Some("Option A · Option B, extra"));
        assert_eq!(multi_output.as_deref(), Some("Option A\nOption B, extra"));
        assert!(crate::app_state::policy::format_question_answers_output("plain text").is_none());
    }

    fn tool_message(id: &str, activity: crate::conversation::ToolActivity) -> ConversationMessage {
        ConversationMessage {
            message_id: id.into(),
            role: MessageRole::Assistant,
            blocks: vec![ContentBlock {
                block_id: format!("{id}:b"),
                content: Some(content_block::Content::ToolActivity(activity)),
            }],
            authored_at_unix_ms: 10,
            delivery_id: None,
        }
    }

    fn tool_activity(
        name: &str,
        summary: Option<&str>,
        result: Vec<crate::conversation::ToolResultPart>,
    ) -> crate::conversation::ToolActivity {
        crate::conversation::ToolActivity {
            id: crate::conversation::ToolActivityId {
                call_id: "call-1".into(),
            },
            name: name.into(),
            summary: summary.map(str::to_owned),
            order: 1,
            state: crate::conversation::ToolState::Succeeded,
            stages: vec![crate::conversation::ToolStage::Settlement],
            progress: None,
            failure_code: None,
            result,
            outcome: crate::conversation::ToolOutcome::Succeeded,
            attempt: None,
            call_missing: false,
            questions: Vec::new(),
        }
    }

    #[test]
    fn non_question_tool_answers_json_is_not_reinterpreted_as_a_question() {
        let raw = r#"{"answers":[{"id":"q1","selected":["A"]}]}"#;
        let message = tool_message(
            "m-bash",
            tool_activity(
                "bash",
                Some("Tool completed"),
                vec![crate::conversation::ToolResultPart::Text(raw.into())],
            ),
        );
        let item = item_from_message(&message, None);
        match &item.blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert!(summary.is_none(), "generic placeholder must stay dropped");
                assert_eq!(output.as_deref(), Some(raw), "raw tool output must survive");
                assert!(questions.is_empty(), "no phantom question prompts");
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn question_like_tool_name_is_not_an_ask_tool_marker() {
        let raw = r#"{"answers":[{"id":"q1","selected":["A"]}]}"#;
        let message = tool_message(
            "m-search",
            tool_activity(
                "search_question_bank",
                Some("Tool completed"),
                vec![crate::conversation::ToolResultPart::Text(raw.into())],
            ),
        );
        let item = item_from_message(&message, None);
        match &item.blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert!(summary.is_none(), "answer JSON must not become a summary");
                assert_eq!(
                    output.as_deref(),
                    Some(raw),
                    "non-question tool output must stay raw"
                );
                assert!(questions.is_empty(), "no phantom question prompts");
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn large_answers_shaped_output_from_a_named_non_question_tool_is_bounded() {
        let custom = "x".repeat(17 * 1024);
        let raw = serde_json::json!({
            "answers": [{"id": "q1", "selected": ["A"], "custom": custom}]
        })
        .to_string();
        let message = tool_message(
            "m-bash-large",
            tool_activity(
                "bash",
                Some("Tool completed"),
                vec![crate::conversation::ToolResultPart::Text(raw)],
            ),
        );
        let item = item_from_message(&message, None);
        match &item.blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert!(summary.is_none());
                assert!(questions.is_empty());
                let output = output.as_deref().expect("bounded raw output");
                assert!(
                    output.len() <= 16 * 1024 + "…".len(),
                    "display output must stay within the 16 KiB cap"
                );
                assert!(output.ends_with('…'));
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn unmerged_generic_result_row_with_large_answers_output_is_bounded() {
        let custom = "x".repeat(17 * 1024);
        let raw = serde_json::json!({
            "answers": [{"id": "q1", "selected": ["A"], "custom": custom}]
        })
        .to_string();
        let mut result = tool_message(
            "m-tool-large",
            tool_activity(
                "Tool",
                Some("Tool completed"),
                vec![crate::conversation::ToolResultPart::Text(raw)],
            ),
        );
        result.role = MessageRole::Tool;
        let mut items = Vec::new();
        insert_committed(&mut items, item_from_message(&result, None));
        assert_eq!(items.len(), 1);
        match &items[0].blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert!(summary.is_none());
                assert!(
                    questions.is_empty(),
                    "an unmerged result row must not keep answer-only prompts"
                );
                let output = output.as_deref().expect("bounded raw output");
                assert!(
                    output.len() <= 16 * 1024 + "…".len(),
                    "unmerged row output must be bounded after coalescing"
                );
                assert!(output.ends_with('…'));
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn large_custom_question_answer_is_merged_onto_the_prompt() {
        let custom = "x".repeat(17 * 1024);
        let raw = serde_json::json!({
            "answers": [{"id": "q1", "selected": ["A"], "custom": custom.clone()}]
        })
        .to_string();
        let mut activity = tool_activity(
            "ask_user_question",
            Some("Tool completed"),
            vec![crate::conversation::ToolResultPart::Text(raw)],
        );
        activity.questions = vec![crate::conversation::ToolQuestionPrompt {
            id: "q1".into(),
            question: "Pick a color".into(),
            header: Some("Color".into()),
            options: vec!["A".into(), "B".into()],
            multi_select: false,
        }];
        let item = item_from_message(&tool_message("m-ask", activity), None);
        match &item.blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert_eq!(questions.len(), 1);
                assert_eq!(questions[0].question, "Pick a color");
                assert_eq!(questions[0].selected, vec!["A"]);
                assert_eq!(questions[0].custom.as_deref(), Some(custom.as_str()));
                assert_ne!(
                    summary.as_deref(),
                    Some("Tool completed"),
                    "generic placeholder must not replace the answer summary"
                );
                assert!(summary.as_deref().is_some_and(|text| text.contains('A')));
                let output = output.as_deref().expect("bounded formatted detail");
                assert!(!output.starts_with('{'), "raw JSON must not be shown");
                assert!(output.contains(&custom));
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn coalesce_merges_answer_envelope_from_a_generic_result_row() {
        use crate::app_state::snapshot::ToolQuestion;
        let mut items = Vec::new();
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "assistant-q".into(),
                role: ItemRole::Assistant,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b1".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-q".into(),
                        name: "ask_user_question".into(),
                        summary: None,
                        state: ToolRunState::Preparing,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: vec![ToolQuestion {
                            id: "q1".into(),
                            question: "Pick a color".into(),
                            header: Some("Color".into()),
                            options: vec!["Red".into(), "Blue".into()],
                            selected: Vec::new(),
                            custom: None,
                            multi_select: false,
                        }],
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 10,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-q-result".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b2".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-q".into(),
                        name: "Tool".into(),
                        summary: None,
                        state: ToolRunState::Succeeded,
                        progress: None,
                        failure_code: None,
                        output: Some(
                            r#"{"answers":[{"id":"q1","selected":["Red"],"custom":"warm"}]}"#
                                .into(),
                        ),
                        questions: Vec::new(),
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 20,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        assert_eq!(items.len(), 1);
        match &items[0].blocks[0].payload {
            BlockPayload::Tool {
                state,
                summary,
                output,
                questions,
                ..
            } => {
                assert_eq!(*state, ToolRunState::Succeeded);
                assert_eq!(summary.as_deref(), Some("Red, warm"));
                assert_eq!(*output, None);
                assert_eq!(questions[0].selected, vec!["Red"]);
                assert_eq!(questions[0].custom.as_deref(), Some("warm"));
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn large_custom_answer_on_a_generic_result_row_merges_onto_prompts() {
        let custom = "x".repeat(17 * 1024);
        let raw = serde_json::json!({
            "answers": [{"id": "q1", "selected": ["A"], "custom": custom.clone()}]
        })
        .to_string();
        let mut prompt = tool_activity("ask_user_question", Some("ask_user_question"), Vec::new());
        prompt.state = crate::conversation::ToolState::Preparing;
        prompt.stages = vec![crate::conversation::ToolStage::Preparation];
        prompt.outcome = crate::conversation::ToolOutcome::Unspecified;
        prompt.questions = vec![crate::conversation::ToolQuestionPrompt {
            id: "q1".into(),
            question: "Pick a color".into(),
            header: Some("Color".into()),
            options: vec!["A".into(), "B".into()],
            multi_select: false,
        }];
        let mut result = tool_message(
            "m-ask-result",
            tool_activity(
                "Tool",
                Some("Tool completed"),
                vec![crate::conversation::ToolResultPart::Text(raw)],
            ),
        );
        result.role = MessageRole::Tool;
        result.authored_at_unix_ms = 20;

        let mut items = Vec::new();
        insert_committed(
            &mut items,
            item_from_message(&tool_message("m-ask", prompt), None),
        );
        insert_committed(&mut items, item_from_message(&result, None));
        assert_eq!(items.len(), 1);
        match &items[0].blocks[0].payload {
            BlockPayload::Tool {
                summary,
                output,
                questions,
                ..
            } => {
                assert_eq!(questions[0].selected, vec!["A"]);
                assert_eq!(questions[0].custom.as_deref(), Some(custom.as_str()));
                assert_ne!(summary.as_deref(), Some("Tool completed"));
                let output = output.as_deref().expect("formatted detail");
                assert!(!output.starts_with('{'), "raw JSON must not be shown");
                assert!(output.contains(&custom));
            }
            other => panic!("expected tool payload, got {other:?}"),
        }
    }

    #[test]
    fn coalesce_tool_calls_merges_question_answers_onto_prompts() {
        use crate::app_state::snapshot::ToolQuestion;
        let mut items = Vec::new();
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "assistant-q".into(),
                role: ItemRole::Assistant,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b1".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-q".into(),
                        name: "ask_user_question".into(),
                        summary: None,
                        state: ToolRunState::Preparing,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: vec![ToolQuestion {
                            id: "q1".into(),
                            question: "Pick a color".into(),
                            header: Some("Color".into()),
                            options: vec!["Red".into(), "Blue".into()],
                            selected: Vec::new(),
                            custom: None,
                            multi_select: false,
                        }],
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 10,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        insert_committed(
            &mut items,
            TimelineItem {
                item_id: "tool-q-result".into(),
                role: ItemRole::Tool,
                state: ItemState::Committed,
                blocks: vec![TimelineBlock {
                    block_id: "b2".into(),
                    streaming: false,
                    payload: BlockPayload::Tool {
                        call_id: "call-q".into(),
                        name: "Tool".into(),
                        summary: Some("Red".into()),
                        state: ToolRunState::Succeeded,
                        progress: None,
                        failure_code: None,
                        output: None,
                        questions: vec![ToolQuestion {
                            id: "q1".into(),
                            question: String::new(),
                            header: None,
                            options: Vec::new(),
                            selected: vec!["Red".into()],
                            custom: Some("warm".into()),
                            multi_select: false,
                        }],
                        attachments: Vec::new(),
                    },
                }],
                authored_at_unix_ms: 20,
                attempt_id: None,
                client_id: None,
                operation_id: None,
                turn_duration_ms: None,
                is_work_only: false,
            },
        );
        assert_eq!(items.len(), 1);
        match &items[0].blocks[0].payload {
            BlockPayload::Tool {
                state,
                summary,
                questions,
                ..
            } => {
                assert_eq!(*state, ToolRunState::Succeeded);
                assert_eq!(summary.as_deref(), Some("Red"));
                assert_eq!(questions.len(), 1);
                assert_eq!(questions[0].question, "Pick a color");
                assert_eq!(questions[0].options, vec!["Red", "Blue"]);
                assert_eq!(questions[0].selected, vec!["Red"]);
                assert_eq!(questions[0].custom.as_deref(), Some("warm"));
            }
            other => panic!("expected Tool payload, got {other:?}"),
        }
    }

    #[test]
    fn empty_reasoning_blocks_are_omitted_from_timeline() {
        let msg = ConversationMessage {
            message_id: "m-empty-reason".into(),
            role: MessageRole::Assistant,
            blocks: vec![
                ContentBlock {
                    block_id: "r-empty".into(),
                    content: Some(content_block::Content::Reasoning(
                        content_block::ReasoningContent {
                            text: "   \n\t ".into(),
                        },
                    )),
                },
                ContentBlock {
                    block_id: "t-1".into(),
                    content: Some(content_block::Content::Text(content_block::TextContent {
                        text: "hello".into(),
                    })),
                },
            ],
            authored_at_unix_ms: 100,
            ..Default::default()
        };
        let item = item_from_message(&msg, None);
        assert_eq!(item.blocks.len(), 1);
        assert!(matches!(
            item.blocks[0].payload,
            BlockPayload::Text { ref text } if text == "hello"
        ));
    }

    #[test]
    fn turn_duration_is_computed_across_single_and_multi_step_turns() {
        let mut items = Vec::new();
        let mut user = message("u1", "hi", 10_000);
        user.role = MessageRole::User;
        insert_committed(&mut items, item_from_message(&user, None));
        insert_committed(
            &mut items,
            item_from_message(&message("a1", "step 1", 25_000), None),
        );
        insert_committed(
            &mut items,
            item_from_message(&message("a2", "done", 70_000), None),
        );
        assert_eq!(items[0].turn_duration_ms, None);
        assert_eq!(items[1].turn_duration_ms, Some(15_000));
        assert_eq!(items[2].turn_duration_ms, Some(60_000));
    }

    #[test]
    fn apply_preview_normalizes_tool_summaries_and_prunes_committed_calls() {
        use crate::conversation::{ToolActivity, ToolActivityId, ToolOutcome, ToolState};

        let make_tool = |call_id: &str,
                         name: &str,
                         summary: Option<&str>,
                         state: ToolState,
                         attempt: Option<AttemptRef>| ToolActivity {
            id: ToolActivityId {
                call_id: call_id.into(),
            },
            name: name.into(),
            summary: summary.map(str::to_owned),
            order: 1,
            state,
            stages: Vec::new(),
            progress: None,
            failure_code: None,
            result: Vec::new(),
            outcome: ToolOutcome::Unspecified,
            attempt,
            call_missing: false,
            questions: Vec::new(),
        };

        let mut preview = LivePreview::default();
        assert!(apply_preview(
            &mut preview,
            &ViewUpdate::ToolActivity(make_tool(
                "c1",
                "bash",
                Some("Tool completed"),
                ToolState::Running,
                Some(attempt("a1")),
            ))
        ));
        assert!(apply_preview(
            &mut preview,
            &ViewUpdate::ToolActivity(make_tool(
                "c2",
                "read",
                Some("src/lib.rs\nextra"),
                ToolState::Running,
                Some(attempt("a1")),
            ))
        ));
        assert_eq!(preview.tools[0].summary, None);
        assert_eq!(preview.tools[1].summary.as_deref(), Some("src/lib.rs"));
        assert_eq!(preview.active_tool_label.as_deref(), Some("src/lib.rs"));

        let committed_tool = ConversationMessage {
            message_id: "tool-c2".into(),
            role: MessageRole::Tool,
            blocks: vec![ContentBlock {
                block_id: "b-c2".into(),
                content: Some(content_block::Content::ToolActivity(make_tool(
                    "c2",
                    "read",
                    None,
                    ToolState::Succeeded,
                    None,
                ))),
            }],
            authored_at_unix_ms: 50,
            delivery_id: None,
        };
        assert!(apply_preview(
            &mut preview,
            &ViewUpdate::Message {
                message: committed_tool,
                origin: None,
                preview_prefix: None,
            }
        ));
        assert_eq!(preview.tools.len(), 1);
        assert_eq!(preview.tools[0].call_id, "c1");
        assert_eq!(preview.active_tool_label.as_deref(), Some("bash"));
    }

    #[test]
    fn coalesce_retry_notices_matches_between_live_and_history_reload() {
        let retry_item = |id: &str, state: &str, summary: &str, ts: i64| TimelineItem {
            item_id: id.into(),
            role: ItemRole::Notice,
            state: ItemState::Committed,
            blocks: vec![TimelineBlock {
                block_id: format!("{id}:b"),
                streaming: false,
                payload: BlockPayload::Notice {
                    category: "RETRY".into(),
                    state: state.into(),
                    summary: Some(summary.into()),
                    count: None,
                },
            }],
            authored_at_unix_ms: ts,
            attempt_id: None,
            client_id: None,
            operation_id: None,
            turn_duration_ms: None,
            is_work_only: false,
        };
        let turn_failed = |id: &str, ts: i64| TimelineItem {
            item_id: id.into(),
            role: ItemRole::Notice,
            state: ItemState::Committed,
            blocks: vec![TimelineBlock {
                block_id: format!("{id}:b"),
                streaming: false,
                payload: BlockPayload::Notice {
                    category: "TURN".into(),
                    state: "FAILED".into(),
                    summary: Some("Turn failed".into()),
                    count: None,
                },
            }],
            authored_at_unix_ms: ts,
            attempt_id: None,
            client_id: None,
            operation_id: None,
            turn_duration_ms: None,
            is_work_only: false,
        };

        let raw = vec![
            retry_item("n-1", "SCHEDULED", "Model request retry scheduled", 100),
            retry_item("n-2", "STARTED", "Model request retry started", 110),
            retry_item("n-3", "SCHEDULED", "Model request retry scheduled", 120),
            retry_item("n-4", "STARTED", "Model request retry started", 130),
            retry_item("n-5", "SCHEDULED", "Model request retry scheduled", 140),
            retry_item("n-6", "STARTED", "Model request retry started", 150),
            turn_failed("n-7", 160),
            retry_item("n-8", "SCHEDULED", "Model request retry scheduled", 200),
            retry_item("n-9", "CANCELLED", "Model request retry cancelled", 210),
        ];

        // 1. Live incremental arrival
        let mut live = Vec::new();
        for item in raw.clone() {
            insert_committed(&mut live, item);
        }

        // 2. Full history replacement
        let mut batch = Vec::new();
        replace_history(&mut batch, raw.clone(), EmptyReplacement::Authoritative);

        assert_eq!(live, batch);
        assert_eq!(live.len(), 3);
        assert_eq!(live[0].item_id, "n-1");
        assert_eq!(live[0].authored_at_unix_ms, 100);
        assert!(matches!(
            &live[0].blocks[0].payload,
            BlockPayload::Notice {
                category,
                state,
                summary: Some(summary),
                count: Some(3),
            } if category == "RETRY"
                && state == "STARTED"
                && summary == "Model request retry started (3)"
        ));
        assert_eq!(live[1].item_id, "n-7");
        assert!(matches!(
            &live[1].blocks[0].payload,
            BlockPayload::Notice {
                category,
                state,
                summary: Some(summary),
                count: None,
            } if category == "TURN" && state == "FAILED" && summary == "Turn failed"
        ));
        assert_eq!(live[2].item_id, "n-8");
        assert!(matches!(
            &live[2].blocks[0].payload,
            BlockPayload::Notice {
                category,
                state,
                summary: Some(summary),
                count: None,
            } if category == "RETRY"
                && state == "CANCELLED"
                && summary == "Model request retry cancelled"
        ));

        // 3. Re-applying a tail history reload must not double-count.
        merge_tail_history(&mut live, raw);
        assert_eq!(live, batch);
    }
}
