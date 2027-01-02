//! Stable CLI output: the `whalerein/client/v1` JSON envelope and human rendering.

use serde_json::{json, Value};
#[cfg(test)]
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::{
    AccountHost, CommandHandle, ConnectionSnapshot, DiagnosticsSnapshot, DownloadOutcome,
    DownloadProgress, ExportManifest, HostInfo, ModelCatalog, PairingHistoryRecord, PendingQueue,
    QuestionPageInfo, SessionKey, SessionList, SessionModel,
};

use std::cell::Cell;

use crate::cli::{Command, ModelAction};

use whalerein_core::attachments::{attachment_extension, default_attachment_name};
use whalerein_core::conversation::{
    content_block, AttemptOutcome, AttemptRef, BlockKind, ConversationMessage, NoticeCategory,
    NoticeState, PreviewPrefix, RunPhase, ToolActivity, ToolResultPart, ViewUpdate,
};
use whalerein_core::history::{HistoryPage, HistorySource, MessageReference};

/// Render one committed message's blocks in source order.
///
/// A preview prefix skips bytes the live stream already printed. Core reports
/// answer and reasoning prefixes separately, so hidden reasoning never offsets
/// visible answer text. Reasoning is omitted unless the caller opted in.
fn render_message_blocks(
    message: &ConversationMessage,
    prefix: Option<PreviewPrefix>,
    show_reasoning: bool,
) -> String {
    let mut lines = Vec::new();
    let mut text_consumed = 0usize;
    let mut reasoning_consumed = 0usize;
    let text_skip = prefix.map_or(0, |prefix| prefix.text_bytes);
    let reasoning_skip = prefix.map_or(0, |prefix| prefix.reasoning_bytes);
    for block in &message.blocks {
        match &block.content {
            Some(content_block::Content::Text(text)) => {
                let kept = suffix_after(&text.text, &mut text_consumed, text_skip);
                if !kept.is_empty() {
                    lines.push(kept);
                }
            }
            Some(content_block::Content::Reasoning(reasoning)) => {
                // Count the prefix even when hidden so a later visible message
                // is not offset by reasoning the user never saw.
                let continued = reasoning_consumed < reasoning_skip;
                let kept = suffix_after(&reasoning.text, &mut reasoning_consumed, reasoning_skip);
                if !show_reasoning || kept.is_empty() {
                    continue;
                }
                if continued {
                    // This block is already on screen; append only its suffix
                    // without repeating the typed marker.
                    lines.push(kept);
                } else {
                    lines.push(format!("[reasoning] {kept}"));
                }
            }
            Some(content_block::Content::Notice(notice)) => {
                let label = notice_label(notice.category, notice.state);
                match notice
                    .summary
                    .as_deref()
                    .filter(|summary| !summary.is_empty())
                {
                    Some(summary) => lines.push(format!("{label} {}", sanitize_field(summary))),
                    None => lines.push(label),
                }
            }
            Some(content_block::Content::ToolActivity(activity)) => {
                lines.push(render_tool_activity(activity));
            }
            Some(content_block::Content::Attachment(attachment)) => {
                lines.push(render_attachment(attachment));
            }
            None => continue,
        }
    }
    // Text blocks can carry internal newlines; joining keeps source order and
    // does not insert a blank line between structured blocks.
    lines.join("\n")
}

/// Committed message body for human output under the reasoning policy.
pub fn render_committed_blocks(message: &ConversationMessage, show_reasoning: bool) -> String {
    render_message_blocks(message, None, show_reasoning)
}

fn notice_category_label(category: NoticeCategory) -> &'static str {
    match category {
        NoticeCategory::Unspecified => "unspecified",
        NoticeCategory::Retry => "retry",
        NoticeCategory::MaxOutput => "max-output",
        NoticeCategory::Compaction => "compaction",
        NoticeCategory::Command => "command",
        NoticeCategory::Context => "context",
        NoticeCategory::Omission => "omission",
        NoticeCategory::UnsupportedContent => "unsupported-content",
        NoticeCategory::Turn => "turn",
    }
}

fn notice_state_label(state: NoticeState) -> &'static str {
    match state {
        NoticeState::Unspecified => "unspecified",
        NoticeState::Scheduled => "scheduled",
        NoticeState::Started => "started",
        NoticeState::Cancelled => "cancelled",
        NoticeState::Completed => "completed",
        NoticeState::Failed => "failed",
        NoticeState::Reached => "reached",
    }
}

fn notice_label(category: NoticeCategory, state: NoticeState) -> String {
    format!(
        "[notice {}/{}]",
        notice_category_label(category),
        notice_state_label(state)
    )
}

fn attachment_display_name(attachment: &content_block::AttachmentContent) -> String {
    if !attachment.name.trim().is_empty() {
        return attachment.name.clone();
    }
    default_attachment_name(&attachment.media_type)
}

/// Intrinsic pixel size suffix for image attachments; empty when unknown.
fn attachment_pixel_suffix(attachment: &content_block::AttachmentContent) -> String {
    if attachment.width > 0 && attachment.height > 0 {
        format!(", {}x{}", attachment.width, attachment.height)
    } else {
        String::new()
    }
}

fn render_attachment(attachment: &content_block::AttachmentContent) -> String {
    format!(
        "[attachment {} ({}, {} bytes{}{})]",
        sanitize_field(&attachment_display_name(attachment)),
        sanitize_field(&attachment.media_type),
        attachment.size,
        attachment_pixel_suffix(attachment),
        if attachment.available {
            ""
        } else {
            ", unavailable"
        }
    )
}

thread_local! {
    static FULL_TOOL_OUTPUT: Cell<bool> = const { Cell::new(false) };
}

/// Set by the CLI before dispatch; human tool-result rendering only.
pub fn set_full_tool_output(full: bool) {
    FULL_TOOL_OUTPUT.with(|value| value.set(full));
}

fn full_tool_output() -> bool {
    FULL_TOOL_OUTPUT.with(Cell::get)
}

/// Human display keeps a tool result bounded. Machine output stays complete.
const TOOL_RESULT_DISPLAY_BYTES: usize = 8 * 1024;

fn bounded_tool_text(text: &str) -> String {
    if full_tool_output() || text.len() <= TOOL_RESULT_DISPLAY_BYTES {
        return text.to_owned();
    }
    let mut end = 0;
    for (index, _) in text.char_indices() {
        if index > TOOL_RESULT_DISPLAY_BYTES {
            break;
        }
        end = index;
    }
    let hidden = text.len().saturating_sub(end);
    format!(
        "{}\n… [{} bytes hidden; use --full to show complete tool output]",
        &text[..end],
        hidden
    )
}

/// One typed tool activity, including the evidenced state and settled result.
fn render_tool_activity(activity: &ToolActivity) -> String {
    let mut header = format!(
        "[tool {} {}]",
        sanitize_field(&activity.name),
        activity.state.as_str()
    );
    if let Some(summary) = activity
        .summary
        .as_deref()
        .filter(|summary| !summary.is_empty())
    {
        header.push(' ');
        header.push_str(&sanitize_field(summary));
    }
    if activity.call_missing {
        header.push_str(" (call record outside the read window)");
    }
    let mut out = header;
    if let Some(progress) = activity
        .progress
        .as_deref()
        .filter(|progress| !progress.is_empty())
    {
        out.push_str(&format!("\n[tool progress] {}", sanitize_field(progress)));
    }
    if let Some(code) = activity
        .failure_code
        .as_deref()
        .filter(|code| !code.is_empty())
    {
        out.push_str(&format!("\n[tool failure] {}", sanitize_field(code)));
    }
    for question in &activity.questions {
        match question
            .header
            .as_deref()
            .map(str::trim)
            .filter(|header| !header.is_empty())
        {
            Some(header) => out.push_str(&format!(
                "\n[question {}] {}",
                sanitize_field(header),
                sanitize_field(&question.question)
            )),
            None => out.push_str(&format!(
                "\n[question] {}",
                sanitize_field(&question.question)
            )),
        }
        if !question.options.is_empty() {
            out.push_str(&format!(
                "\n[question options] {}",
                question
                    .options
                    .iter()
                    .map(|option| sanitize_field(option))
                    .collect::<Vec<_>>()
                    .join(" · ")
            ));
        }
    }
    for part in &activity.result {
        match part {
            ToolResultPart::Text(text) if !text.is_empty() => {
                out.push_str(&format!(
                    "\n[tool result] {}",
                    sanitize_field(&bounded_tool_text(text))
                ));
            }
            ToolResultPart::Text(_) => {}
            ToolResultPart::Attachment(attachment) => {
                out.push('\n');
                out.push_str(&render_attachment(attachment));
            }
        }
    }
    out
}

fn tool_result_json(part: &ToolResultPart) -> Value {
    match part {
        ToolResultPart::Text(text) => json!({"type": "text", "text": text}),
        ToolResultPart::Attachment(attachment) => attachment_json(attachment),
    }
}

fn tool_activity_json(activity: &ToolActivity) -> Value {
    let stages: Vec<&str> = activity
        .stages
        .iter()
        .map(|stage| stage.as_str_name())
        .collect();
    json!({
        "call_id": activity.id.call_id,
        "name": activity.name,
        "summary": activity.summary,
        "state": activity.state.as_str(),
        "stages": stages,
        "progress": activity.progress,
        "failure_code": activity.failure_code,
        "result": activity.result.iter().map(tool_result_json).collect::<Vec<_>>(),
        "questions": activity
            .questions
            .iter()
            .map(|question| json!({
                "id": question.id,
                "question": question.question,
                "header": question.header,
                "options": question.options,
                "multi_select": question.multi_select,
            }))
            .collect::<Vec<_>>(),
        "call_missing": activity.call_missing,
    })
}

fn attachment_json(attachment: &content_block::AttachmentContent) -> Value {
    json!({
        "name": attachment.name,
        "media_type": attachment.media_type,
        "size": attachment.size,
        "available": attachment.available,
        "reference": attachment.attachment_ref,
    })
}

fn content_block_json(
    block: &whalerein_core::conversation::ContentBlock,
    show_reasoning: bool,
) -> Option<Value> {
    Some(match &block.content {
        Some(content_block::Content::Text(text)) => {
            json!({"block_id": block.block_id, "type": "text", "text": text.text})
        }
        Some(content_block::Content::Reasoning(reasoning)) if show_reasoning => json!({
            "block_id": block.block_id,
            "type": "reasoning",
            "text": reasoning.text,
        }),
        // Hidden reasoning is omitted entirely so default JSON cannot leak it
        // or even its position.
        Some(content_block::Content::Reasoning(_)) => return None,
        Some(content_block::Content::ToolActivity(activity)) => {
            let mut value = tool_activity_json(activity);
            value["block_id"] = json!(block.block_id);
            value["type"] = json!("tool_activity");
            value
        }
        Some(content_block::Content::Notice(notice)) => json!({
            "block_id": block.block_id,
            "type": "notice",
            "category": notice.category.as_str_name(),
            "state": notice.state.as_str_name(),
            "summary": notice.summary,
        }),
        Some(content_block::Content::Attachment(attachment)) => {
            let mut value = attachment_json(attachment);
            value["block_id"] = json!(block.block_id);
            value["type"] = json!("attachment");
            value
        }
        None => json!({"block_id": block.block_id, "type": "unavailable"}),
    })
}

/// Core-owned message value for JSON output. Reasoning is present only when
/// the caller opted in.
pub fn message_json(message: &ConversationMessage, show_reasoning: bool) -> Value {
    json!({
        "message_id": message.message_id,
        "role": message.role.as_str_name(),
        "authored_at_unix_ms": message.authored_at_unix_ms,
        "blocks": message
            .blocks
            .iter()
            .filter_map(|block| content_block_json(block, show_reasoning))
            .collect::<Vec<_>>(),
    })
}

/// Shell-safe quoting for values a user will paste into a supported shell.
///
/// Single quotes preserve every byte; an embedded quote is closed, escaped and
/// reopened. Control characters and command substitutions therefore stay
/// literal arguments instead of becoming shell syntax.
pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/@".contains(&byte))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn history_source_label(source: HistorySource) -> &'static str {
    match source {
        HistorySource::Online => "online",
        HistorySource::Cache => "cache",
    }
}

fn attachment_save_command(key: &SessionKey, reference: &str, name: Option<&str>) -> String {
    let name = name
        .map(|name| format!(" --name {}", shell_quote(name)))
        .unwrap_or_default();
    format!(
        "whalerein session download {} {} --host {} --to <DIR>{name}",
        shell_quote(&key.session_id),
        shell_quote(reference),
        shell_quote(&key.host_id)
    )
}

/// Duplicate display names would make two save commands collide in one
/// directory. The first keeps the Source suggestion; later ones get a stable
/// media-derived name so each printed command is directly usable.
fn attachment_name_overrides(
    attachments: &[content_block::AttachmentContent],
) -> Vec<Option<String>> {
    // Reserve every save-producing Source name up front, case-folded for
    // default case-insensitive filesystems. A generated name must not collide
    // with an earlier name, a later Source suggestion, or another generated
    // name.
    let mut reserved: std::collections::HashSet<String> = attachments
        .iter()
        .filter(|attachment| attachment.available && !attachment.attachment_ref.is_empty())
        .map(|attachment| attachment_display_name(attachment).to_ascii_lowercase())
        .collect();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut overrides = Vec::with_capacity(attachments.len());
    let mut position = 0usize;
    for attachment in attachments {
        if !attachment.available || attachment.attachment_ref.is_empty() {
            overrides.push(None);
            continue;
        }
        let display = attachment_display_name(attachment);
        position += 1;
        if seen.insert(display.to_ascii_lowercase()) {
            overrides.push(None);
        } else {
            let extension = attachment_extension(&attachment.media_type);
            let mut index = position;
            loop {
                let candidate = format!("attachment-{index}.{extension}");
                if reserved.insert(candidate.to_ascii_lowercase()) {
                    overrides.push(Some(candidate));
                    break;
                }
                index += 1;
            }
        }
    }
    overrides
}

/// One verified attachment save as machine data.
///
/// `target` is added by the command runner when it is not already present. The
/// opaque reference is echoed so a caller can correlate the save with the
/// history attachment row.
pub fn download_data(key: &SessionKey, reference: &str, outcome: &DownloadOutcome) -> Value {
    json!({
        "target": key,
        "reference": reference,
        "path": outcome.path.to_string_lossy(),
        "name": outcome.name,
        "bytes": outcome.bytes,
        "sha256": outcome.sha256,
        "media_type": outcome.media_type,
        "verified": outcome.verified,
    })
}

/// Human success for one committed save. It is rendered only after Core
/// returned a verified outcome, never while a transfer is still running.
pub fn render_download(outcome: &DownloadOutcome) -> String {
    format!(
        "Saved: {}\nBytes: {}\nMedia type: {}\nSHA-256: {}\nVerified: {}\n",
        outcome.path.to_string_lossy(),
        outcome.bytes,
        sanitize_field(&outcome.media_type),
        outcome.sha256,
        if outcome.verified { "yes" } else { "no" }
    )
}

/// Throttled progress presentation for the stderr stream.
///
/// Emits the declared total once at the start, then at most about ten updates
/// plus the final declaration. It never carries a local path, filename or
/// attachment content. `--json` yields one structured event per line; human
/// mode yields one line with byte counts and a percentage.
#[derive(Debug)]
pub struct DownloadProgressRenderer {
    json: bool,
    started: bool,
    last_received: u64,
    last_total: u64,
    next_received: u64,
}

impl DownloadProgressRenderer {
    pub fn new(json: bool) -> Self {
        Self {
            json,
            started: false,
            last_received: 0,
            last_total: 0,
            next_received: 0,
        }
    }

    /// Return the next bounded progress line, or `None` when this update is
    /// below the throttle threshold or repeats the previous event.
    pub fn report(&mut self, progress: DownloadProgress) -> Option<String> {
        let total = progress.total;
        let step = progress_step(total);
        let repeated =
            self.started && progress.received == self.last_received && total == self.last_total;
        let final_declaration =
            total > 0 && progress.received >= total && self.last_received < total;
        if repeated
            || (self.started && progress.received < self.next_received && !final_declaration)
        {
            return None;
        }
        if !self.started {
            self.started = true;
            self.next_received = step;
        } else {
            self.next_received = progress.received.saturating_add(step).max(step);
        }
        self.last_received = progress.received;
        self.last_total = total;
        Some(self.render(progress))
    }

    fn render(&self, progress: DownloadProgress) -> String {
        if self.json {
            let mut line = json!({
                "event": "download_progress",
                "received": progress.received,
                "total": progress.total,
            })
            .to_string();
            line.push('\n');
            line
        } else if progress.total == 0 {
            "Progress: 0/0 bytes (complete)\n".to_owned()
        } else {
            let percent = progress
                .received
                .saturating_mul(100)
                .checked_div(progress.total)
                .unwrap_or(100);
            format!(
                "Progress: {}/{} bytes ({}%)\n",
                progress.received, progress.total, percent
            )
        }
    }
}

fn progress_step(total: u64) -> u64 {
    const MIN_STEP: u64 = 1024 * 1024;
    (total / 10).max(MIN_STEP).max(1)
}

fn attachment_rows(messages: &[ConversationMessage]) -> Vec<content_block::AttachmentContent> {
    let mut attachments = Vec::new();
    for message in messages {
        for block in &message.blocks {
            match &block.content {
                Some(content_block::Content::Attachment(attachment)) => {
                    attachments.push(attachment.clone());
                }
                Some(content_block::Content::ToolActivity(activity)) => {
                    for part in &activity.result {
                        if let ToolResultPart::Attachment(attachment) = part {
                            attachments.push(attachment.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    attachments
}

fn attachments_json(
    key: &SessionKey,
    attachments: &[content_block::AttachmentContent],
) -> Vec<Value> {
    let overrides = attachment_name_overrides(attachments);
    attachments
        .iter()
        .zip(overrides)
        .map(|(attachment, override_name)| {
            let mut value = attachment_json(attachment);
            value["save_command"] = if attachment.available && !attachment.attachment_ref.is_empty()
            {
                json!(attachment_save_command(
                    key,
                    &attachment.attachment_ref,
                    override_name.as_deref()
                ))
            } else {
                Value::Null
            };
            value
        })
        .collect()
}

fn render_attachment_rows(
    key: &SessionKey,
    attachments: &[content_block::AttachmentContent],
) -> String {
    let mut out = String::new();
    let overrides = attachment_name_overrides(attachments);
    for (attachment, override_name) in attachments.iter().zip(overrides) {
        out.push_str(&format!(
            "Attachment: {} ({}, {} bytes{}{})\n",
            sanitize_field(&attachment_display_name(attachment)),
            sanitize_field(&attachment.media_type),
            attachment.size,
            attachment_pixel_suffix(attachment),
            if attachment.available {
                ""
            } else {
                ", unavailable"
            }
        ));
        if attachment.available && !attachment.attachment_ref.is_empty() {
            out.push_str(&format!(
                "  Save: {}\n",
                attachment_save_command(key, &attachment.attachment_ref, override_name.as_deref())
            ));
            if attachment.media_type.starts_with("image/") && attachment.size > 32 * 1024 * 1024 {
                out.push_str(&format!(
                    "  Large image: decoding may use about {} MiB of memory.\n",
                    attachment.size.div_ceil(1024 * 1024)
                ));
            }
        } else {
            out.push_str(
                "  The Source did not expose readable bytes for this occurrence; no save action is available.\n",
            );
        }
    }
    out
}

fn history_continue_command(key: &SessionKey, continuation: &str, from_cache: bool) -> String {
    // A cache-sourced continuation must be read with `--cache`: the online
    // read rejects its token as `snapshot_required`.
    let cache = if from_cache { " --cache" } else { "" };
    format!(
        "whalerein session history {} --host {}{cache} --continuation {}",
        shell_quote(&key.session_id),
        shell_quote(&key.host_id),
        shell_quote(continuation)
    )
}

/// Human output for one independent history page. Messages are chronological
/// within the page; a continuation points toward older history.
pub fn render_history_page(key: &SessionKey, page: &HistoryPage, show_reasoning: bool) -> String {
    let mut out = format!(
        "Source: {}\nProjection: {}\nSession: {} / {}\n",
        history_source_label(page.source),
        sanitize_field(&page.projection),
        sanitize_field(&key.host_id),
        sanitize_field(&key.session_id)
    );
    if page.messages.is_empty() {
        out.push_str(if page.source == HistorySource::Cache {
            "No committed messages in the local cache.\n"
        } else {
            "No committed messages in this page.\n"
        });
    }
    for message in &page.messages {
        let body = render_message_blocks(message, None, show_reasoning);
        if body.is_empty() {
            continue;
        }
        out.push_str(&format!("[{}] {body}\n", message.role.as_str_name()));
    }
    out.push_str(&render_attachment_rows(
        key,
        &attachment_rows(&page.messages),
    ));
    match &page.continuation {
        Some(continuation) if !page.complete => {
            let token = continuation.to_string();
            out.push_str(&format!(
                "Continuation: {token}\nContinue older history:\n  {}\n",
                history_continue_command(key, &token, page.source == HistorySource::Cache)
            ));
        }
        _ => out.push_str("End of history: the oldest message in this cut was reached.\n"),
    }
    out
}

/// JSON data for one independent history page.
pub fn history_page_data(key: &SessionKey, page: &HistoryPage, show_reasoning: bool) -> Value {
    let attachments = attachment_rows(&page.messages);
    json!({
        "target": key,
        "source": history_source_label(page.source),
        "projection": page.projection,
        "complete": page.complete,
        "messages": page
            .messages
            .iter()
            .map(|message| message_json(message, show_reasoning))
            .collect::<Vec<_>>(),
        "activities": page.activities.iter().map(tool_activity_json).collect::<Vec<_>>(),
        "attachments": attachments_json(key, &attachments),
        "continuation": page.continuation.as_ref().map(ToString::to_string),
    })
}

/// Human output for one exact committed-message read.
pub fn render_history_message(
    key: &SessionKey,
    reference: &MessageReference,
    message: &ConversationMessage,
    show_reasoning: bool,
) -> String {
    let mut out = format!(
        "Source: online\nProjection: {}\nMessage: {}\n",
        sanitize_field(reference.projection_id()),
        sanitize_field(&message.message_id)
    );
    let body = render_message_blocks(message, None, show_reasoning);
    if !body.is_empty() {
        out.push_str(&format!("[{}] {body}\n", message.role.as_str_name()));
    }
    out.push_str(&render_attachment_rows(
        key,
        &attachment_rows(std::slice::from_ref(message)),
    ));
    out.push_str(&format!("Reference: {}\n", reference.to_token()));
    out
}

/// JSON data for one exact committed-message read.
pub fn history_message_data(
    key: &SessionKey,
    reference: &MessageReference,
    message: &ConversationMessage,
    show_reasoning: bool,
) -> Value {
    let attachments = attachment_rows(std::slice::from_ref(message));
    json!({
        "target": key,
        "source": "online",
        "projection": reference.projection_id(),
        "message": message_json(message, show_reasoning),
        "attachments": attachments_json(key, &attachments),
        "reference": reference.to_token(),
    })
}

/// Consume one text-like block against a byte prefix already streamed.
fn suffix_after(text: &str, consumed: &mut usize, skip: usize) -> String {
    let start = *consumed;
    *consumed += text.len();
    if start >= skip {
        return text.to_owned();
    }
    let remaining = skip - start;
    if remaining >= text.len() {
        String::new()
    } else {
        text.get(remaining..).unwrap_or_default().to_owned()
    }
}

fn attempt_outcome_label(outcome: AttemptOutcome) -> &'static str {
    match outcome {
        AttemptOutcome::Committed => "committed",
        AttemptOutcome::Abandoned => "abandoned",
        AttemptOutcome::Interrupted => "interrupted",
        AttemptOutcome::AttemptFailed => "failed",
        AttemptOutcome::Unspecified => "ended",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub code: String,
    pub message: String,
    /// Stable client action from the shared `ErrorCode` contract
    /// (`proto/v1/error_codes.json`), plus Core-local actions for codes that
    /// the protocol does not carry (`manage_devices` for Cloud
    /// `device_quota_exceeded`). An `upgrade` action is terminal for the
    /// current attempt and must never be presented as a retry.
    pub action: String,
    pub diagnostic_id: Option<String>,
    pub layer: Option<String>,
}

impl CliError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        Self {
            action: error_action(&code).to_owned(),
            code,
            message: message.into(),
            diagnostic_id: None,
            layer: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliOutcome {
    pub command: String,
    pub data: Option<Value>,
    pub error: Option<CliError>,
    pub human: String,
    pub exit: u8,
}

impl CliOutcome {
    pub fn success(command: &Command, data: Value, human: impl Into<String>) -> Self {
        Self {
            command: command.name().to_owned(),
            data: Some(data),
            error: None,
            human: human.into(),
            exit: 0,
        }
    }

    pub fn local_failure(
        command: &Command,
        code: &str,
        message: impl Into<String>,
        exit: u8,
    ) -> Self {
        Self {
            command: command.name().to_owned(),
            data: None,
            error: Some(CliError::new(code, message)),
            human: String::new(),
            exit,
        }
    }

    /// A local failure that must stay forensically traceable. Unknown-result
    /// outcomes get the same diagnostic identity as Core-produced failures so
    /// the bounded `last-failure.json` history can be exported afterwards.
    pub fn local_failure_with_diagnostic(
        command: &Command,
        code: &str,
        message: impl Into<String>,
        exit: u8,
        diagnostic_id: &str,
    ) -> Self {
        let mut outcome = Self::local_failure(command, code, message, exit);
        if let Some(error) = outcome.error.as_mut() {
            error.diagnostic_id = Some(diagnostic_id.to_owned());
        }
        outcome
    }

    /// A failure that happened outside a parsed subcommand (usage error or an
    /// invalid environment variable). The envelope names `cli` because no
    /// command ran.
    pub fn cli_failure(code: &str, message: impl Into<String>, exit: u8) -> Self {
        Self {
            command: "cli".to_owned(),
            data: None,
            error: Some(CliError::new(code, message)),
            human: String::new(),
            exit,
        }
    }

    /// A lifecycle outcome is a terminal domain result. FAILED and UNKNOWN keep
    /// their data payload for JSON while still returning a non-zero exit.
    pub fn lifecycle(
        command: &Command,
        handle: &CommandHandle,
        code: &str,
        human: String,
        exit: u8,
    ) -> Self {
        Self {
            command: command.name().to_owned(),
            data: Some(command_data(handle)),
            error: (exit != 0).then(|| CliError::new(code, human.clone())),
            human,
            exit,
        }
    }

    pub(crate) fn set_session_target(&mut self, command: &Command, target: &SessionKey) {
        let data = self.data.get_or_insert_with(|| json!({}));
        if let Some(object) = data.as_object_mut() {
            object.entry("target").or_insert_with(|| json!(target));
        }
        if matches!(command, Command::Tail { .. }) {
            if let Some(error) = self
                .error
                .as_mut()
                .filter(|error| error.code == "unsupported_capability")
            {
                let history = format!(
                    "session history {} --host {}",
                    shell_quote(&target.session_id),
                    shell_quote(&target.host_id),
                );
                error.message = format!(
                    "Live watch is unavailable for this session. To read saved messages, use the same CLI configuration and run `whalerein {history}`."
                );
                error.action = "fix_input".to_owned();
            }
        }
    }

    pub fn to_json(&self) -> Value {
        match &self.error {
            Some(error) => {
                let mut value = json!({
                    "schema": "whalerein/client/v1",
                    "command": self.command,
                    "error": {
                        "code": error.code,
                        "message": error.message,
                        "action": error.action,
                    }
                });
                if let Some(data) = &self.data {
                    value["data"] = data.clone();
                }
                if let Some(id) = &error.diagnostic_id {
                    value["error"]["diagnostic_id"] = json!(id);
                }
                if let Some(layer) = &error.layer {
                    value["error"]["layer"] = json!(layer);
                }
                value
            }
            None => json!({
                "schema": "whalerein/client/v1",
                "command": self.command,
                "data": self.data,
            }),
        }
    }

    pub fn render(&self) -> String {
        if !self.human.is_empty() {
            return self.human.clone();
        }
        if let Some(error) = &self.error {
            let message = sanitize_field(&error.message);
            let mut text = format!("error: {message} ({})\n", error.code);
            if let Some(id) = &error.diagnostic_id {
                text.push_str(&format!("Diagnostic ID: {}\n", sanitize_field(id)));
            }
            return text;
        }
        format!(
            "{}\n",
            serde_json::to_string_pretty(&self.data).unwrap_or_default()
        )
    }
}

/// Stable client action for a CLI error code.
///
/// Wire names use Core's shared `error_code_action`; the local codes that have
/// no wire code are classified here. `device_quota_exceeded` is a Cloud-only
/// Core code, so it keeps `CoreError::action()`'s `manage_devices` action
/// instead of falling through to the generic `retry` default. The Standalone
/// failure codes keep the action `CoreError::action()` gives their variant:
/// invalid invitations and insecure downgrades fix the input, a server mismatch
/// re-authenticates, an untrusted certificate fixes the configured trust, a
/// denied local-network permission retries after the operator grants it, and an
/// expired one-time invitation restarts pairing with a fresh confirmed
/// invitation (it can never succeed on retry; Wire `restart_pairing`).
pub fn error_action(code: &str) -> &'static str {
    match code {
        "invalid_configuration" => "fix_input",
        // Core-local app-state codes have no wire row and must never inherit
        // the generic `retry` fallback. No conversation can be opened across
        // live one-shot `app` invocations (`not_open`), and a stale catalog or
        // unknown scenario id is fixed by the caller, not by resending.
        // `unknown_scenario` keeps its exit-9 unsupported band but uses
        // `fix_input` like Core's error surface: the id is caller input and
        // `whalerein app scenarios` lists the ids this build accepts. `upgrade`
        // stays reserved for peer/protocol incompatibility.
        "not_open" | "stale_catalog" | "unknown_scenario" => "fix_input",
        // Core-local action for the Cloud workspace device quota; the
        // protocol error table does not carry this Cloud-only code.
        "device_quota_exceeded" => "manage_devices",
        "removal_review_required" => "review_in_console",
        "cancelled" | "timeout" | "host_offline" | "unavailable" | "cache_error"
        | "security_error" | "internal" | "operation_failed" | "channel_mismatch"
        | "internal_error" | "other" => "retry",
        "unknown" | "rejected" => "refresh",
        "revoked" | "not_paired" => "reauth",
        // Core-local re-authentication codes keep the exit-4 reauth action
        // instead of falling through to the generic retry default.
        "authentication_required" | "authorization_expired" | "authority_closed" => "reauth",
        // A changed Host fingerprint is a refresh-class conflict in Core.
        "host_fingerprint_mismatch" => "refresh",
        "tls_untrusted" | "invitation_invalid" | "insecure_downgrade" => "fix_input",
        "server_mismatch" => "reauth",
        "local_network_denied" => "retry",
        // A one-time invitation cannot be retried: start over with a fresh
        // confirmed invitation. Matches `CoreError::InvitationExpired.action()`.
        "invitation_expired" => "restart_pairing",
        _ => whalerein_core::api::classify_error_code(code).map_or("retry", |error| error.action),
    }
}

/// Exit code for a `LifecycleReceipt::reason_code`.
///
/// `PREFLIGHT_*` and `NATIVE_*` wrap the underlying `ErrorCode` name, so they
/// inherit that code's WIRE exit value instead of falling through to a generic
/// "unavailable". Reasons that are not wire codes are classified by phase:
/// preflight failures prove that no native effect happened; post-entry failures
/// stay unavailable unless the reason itself is more specific.
pub fn lifecycle_reason_exit_code(reason_code: &str) -> u8 {
    lifecycle_reason_classification(reason_code).1
}

/// Shared wire-name and exit classification for a lifecycle `reason_code`.
fn lifecycle_reason_classification(reason_code: &str) -> (Option<&'static str>, u8) {
    for prefix in ["PREFLIGHT_", "NATIVE_"] {
        if let Some(suffix) = reason_code.strip_prefix(prefix) {
            return whalerein_core::api::classify_error_code(suffix)
                .map_or((None, 5), |error| (Some(error.name), error.exit_code));
        }
    }
    match reason_code {
        "INVALID_ARGUMENT" => (Some("invalid_argument"), 2),
        "WORKSPACE_NOT_FOUND" | "PRESET_NOT_FOUND" | "SOURCE_NOT_FOUND" => (Some("not_found"), 3),
        "WORKSPACE_UNAVAILABLE" | "PRESET_UNAVAILABLE" | "SOURCE_NO_COMPLETE_TURN" => {
            (Some("conflict"), 8)
        }
        // A Host process interrupted before the native effect proves the
        // operation did not happen; it is an availability failure (retryable
        // is false, so nothing retries automatically). Other non-wire reasons
        // keep the same generic phase exit and no wire name.
        _ => (None, 5),
    }
}

pub fn core_error_outcome(command: &Command, error: whalerein_core::CoreError) -> CliOutcome {
    core_error_outcome_for(command, error, None)
}

/// Core error projection with the resolved Host-qualified session target.
///
/// Recovery commands in history/download guidance must rerun against the same
/// Host and the resolved session id, never the raw positional selector.
pub(crate) fn core_error_outcome_for(
    command: &Command,
    error: whalerein_core::CoreError,
    target: Option<&SessionKey>,
) -> CliOutcome {
    let code = error.code().to_owned();
    let exit = error.exit_code();
    // Attachment failures name the preserved destination state and the exact
    // recovery step. Read the diagnostic detail before the typed error moves.
    let detail = error.to_string();
    // Guidance follows the shared action contract. `upgrade` is terminal: the
    // message names the side to upgrade and never suggests retrying the same
    // request.
    let message = match (code.as_str(), command) {
        (_, Command::SessionDownload { session, .. }) => {
            download_failure_message_for(&detail, &code, session, target)
        }
        ("authentication_required", _) => "Cloud sign-in must be refreshed. Run `whalerein login`.".into(),
        ("authorization_expired", _) => "The pairing authorization expired. Run `whalerein login` and recover the original operation.".into(),
        ("unauthorized", Command::Hosts | Command::Connect { .. }) => {
            "Cloud authorization is required. Run `whalerein login` and check that the account can access the Host.".into()
        }
        ("not_paired", _) => format!(
            "{}. For Cloud, run `whalerein login` if signed out, then `whalerein host list` and `whalerein host connect HOST`. For Standalone, run `whalerein host connect --invite-stdin`.",
            error
        ),
        ("host_fingerprint_mismatch", _) => format!(
            "{}; verify the Host fingerprint out of band first. Only after confirming the Host identity, run `whalerein device forget --local-only --yes` (or `whalerein device revoke --yes` while the old authorization is still valid) and pair again with `whalerein host connect --invite-stdin`. Do not re-pair against an unverified fingerprint",
            error
        ),
        (
            "approval_rejected",
            Command::Connect { .. } | Command::Recover { .. },
        ) => format!(
            "{}; the Host owner rejected this pairing request. Ask the owner to approve the device in the local Hub window, then start over with a fresh invitation (`whalerein host connect --invite-stdin`). A rejected invitation cannot be reused",
            error
        ),
        (
            "expired",
            Command::Connect {
                invite_stdin: true, ..
            },
        ) => format!(
            "{}; the one-time pairing request expired before the Host owner approved it. Retry pairing only with a fresh invitation (`whalerein host connect --invite-stdin`); the expired invitation cannot be reused",
            error
        ),
        (
            "pairing_fenced" | "pairing_committed_unavailable",
            Command::Connect { .. } | Command::Recover { .. },
        ) => format!(
            "{}; the unfinished pairing intent can no longer commit. Review retained pairings with `whalerein operation list`, then start a new pairing: for Standalone use a fresh invitation (`whalerein host connect --invite-stdin`); for Cloud run `whalerein host connect` again",
            error
        ),
        (
            "pairing_committed_unconfirmed",
            Command::Connect { .. } | Command::Recover { .. },
        ) => format!(
            "{}; the pairing FINISH committed but Host confirmation is unavailable. Inspect retained pairings with `whalerein operation list`, verify the Host's grants out of band, and do not pair again blindly while the original grant may exist",
            error
        ),
        ("invitation_expired", _) => format!(
            "{}; the one-time invitation expired. Start again with a fresh invitation (`whalerein host connect --invite-stdin`); an expired invitation cannot be reused",
            error
        ),
        ("invitation_invalid", _) => format!(
            "{}; request a fresh invitation from the Host owner and pair again with `whalerein host connect --invite-stdin`; an unknown or already-used invitation cannot be reused",
            error
        ),
        ("unsupported_capability", Command::Send { .. }) => format!(
            "{}; the selected delivery mode is unavailable on this Host; check its runtime compatibility and upgrade the Host plugin if needed",
            error
        ),
        ("unsupported_capability", _) => format!(
            "{}; the Host does not advertise this capability; upgrade the Host plugin or use a supported command (do not retry the same request)",
            error
        ),
        (
            "invalid_argument",
            Command::Model {
                action: ModelAction::Set { .. },
            },
        ) => format!(
            "{}; the Host rejected this provider/model and no change was made — run `whalerein session models --host <host>`, then retry only after that provider is advertised and healthy",
            error
        ),
        (
            "unavailable",
            Command::Model {
                action: ModelAction::Set { .. },
            },
        ) => format!(
            "{}; no change is confirmed. If `whalerein session models` lists the provider as failed, retry only after the provider recovers; if the Host is offline, retry when it reconnects",
            error
        ),
        (
            "not_found",
            Command::Model {
                action: ModelAction::Set { .. },
            },
        ) => format!(
            "{}; nothing changed — verify the session with `whalerein session list --host <host>` and the selection with `whalerein session models --host <host>`",
            error
        ),
        ("unknown", Command::Model { .. }) => format!(
            "{}; the selection may or may not have been applied — do not resend it; inspect `whalerein operation list` and recover the command with `whalerein operation recover <request-id>`, or run `whalerein session model get <session-id>` to confirm",
            error
        ),
        ("unknown", Command::Interrupt { .. }) => format!(
            "{}; the interrupt may or may not have stopped the session — do not resend it; inspect `whalerein operation list` and recover the command with `whalerein operation recover <request-id>` before retrying",
            error
        ),
        ("unknown", Command::Approve { .. } | Command::Reject { .. }) => format!(
            "{}; the approval decision may or may not have been applied — do not resend it; inspect `whalerein operation list`, recover the command with `whalerein operation recover <request-id>`, and re-read `whalerein session approval list <session-id>` to confirm",
            error
        ),
        ("unknown", Command::Queue { .. }) => format!(
            "{}; the queue change may or may not have been applied — do not resend it; inspect `whalerein operation list`, recover the command with `whalerein operation recover <request-id>`, then verify with `whalerein session queue list <session-id>`",
            error
        ),
        ("unknown", Command::Recover { request }) => format!(
            "{}; recovery may already have completed the original operation — do not resend the original command; inspect `whalerein operation list`, then retry `whalerein operation recover {}`",
            error,
            sanitize_field(request)
        ),
        ("unknown", _) => format!(
            "{}; the outcome is unknown — do not resend it; inspect `whalerein operation list` and recover the command with `whalerein operation recover <request-id>`",
            error
        ),
        ("snapshot_required", Command::Questions { .. }) => format!(
            "{}; question pagination state changed across a restart — re-run `whalerein session question list <session-id>` without --cursor",
            error
        ),
        (
            "snapshot_required" | "invalid_argument",
            Command::History {
                session,
                cache: true,
                continuation: Some(_),
                ..
            },
        ) => format!(
            "{}; the history continuation is stale, expired, or belongs to another session — restart traversal with `{} --cache` (without --continuation)",
            error,
            history_recovery_hint(target, session)
        ),
        (
            "snapshot_required" | "invalid_argument",
            Command::History {
                session,
                continuation: Some(_),
                ..
            },
        ) => format!(
            "{}; the history continuation is stale, expired, or belongs to another session — restart traversal with `{}` (without --continuation)",
            error,
            history_recovery_hint(target, session)
        ),
        (
            "snapshot_required" | "invalid_argument" | "not_found",
            Command::History {
                session,
                message: Some(_),
                ..
            },
        ) => format!(
            "{}; the committed message reference is stale or unavailable — refresh history with `{}` and retry the exact read. Do not resend the message",
            error,
            history_recovery_hint(target, session)
        ),
        ("snapshot_required", Command::History { session, .. }) => format!(
            "{}; the content projection changed — re-run `{}` to start a new traversal",
            error,
            history_recovery_hint(target, session)
        ),
        ("selection_required", _) => format!(
            "{}; several Agents are eligible. Run `whalerein agent list --host <host-id>`, then retry the same command with `--agent <agent-id>`",
            error
        ),
        ("instance_unavailable", _) => format!(
            "{}; the selected Agent is unknown, unchecked, offline or stale. Run `whalerein agent list --host <host-id>` to refresh the checked list before retrying",
            error
        ),
        (
            "payload_digest_mismatch" | "approval_version_mismatch",
            Command::Approve { .. } | Command::Reject { .. },
        ) => format!(
            "{}; the approval changed or the digest is not the public routed digest. Re-read it with `whalerein session approval list <session-id>` and decide again from the refreshed value",
            error
        ),
        (
            "approval_expired",
            Command::Approve { .. } | Command::Reject { .. },
        ) => format!(
            "{}; the approval expired before the decision was applied, so the refusal never reached the Source adapter. Request a fresh list with `whalerein session approval list <session-id>`; if the Source still needs a decision it will appear there as a new pending approval",
            error
        ),
        (
            "approval_already_resolved",
            Command::Approve { .. } | Command::Reject { .. },
        ) => format!(
            "{}; the approval was already resolved elsewhere, so this decision was refused before reaching the Source. Refresh the list with `whalerein session approval list <session-id>` before deciding again",
            error
        ),
        (
            "approval_unavailable",
            Command::Approve { .. } | Command::Reject { .. },
        ) => format!(
            "{}; the approval cannot be resolved right now, so the refusal never reached the Source adapter. Retry the same command later, or re-read `whalerein session approval list <session-id>` first",
            error
        ),
        // Question answers carry the reviewed batch guard across an interactive
        // prompt. A refusal that comes back from the peer means the batch
        // changed or expired under the answer; local `conflict` errors (for
        // example a `--command-id` bound to another operation) already name
        // their own correction and must not be rewritten as a stale batch.
        ("conflict", Command::Answer { .. })
            if matches!(
                &error,
                whalerein_core::CoreError::Host { .. }
                    | whalerein_core::CoreError::Api { .. }
                    | whalerein_core::CoreError::Source { .. }
            ) =>
        {
            format!(
                "{}; the question batch changed, was already answered, or did not match the reviewed facts, so this answer was not applied. Refresh it with `whalerein session question list <session-id>` and answer from the refreshed batch",
                error
            )
        }
        ("expired", Command::Answer { .. }) => format!(
            "{}; the question batch expired before this answer was applied. Refresh it with `whalerein session question list <session-id>`; if the Source still shows it, answer from the refreshed batch",
            error
        ),
        ("not_found", Command::Answer { .. }) => format!(
            "{}; the question batch is no longer available. Refresh it with `whalerein session question list <session-id>` and answer only from the current batch",
            error
        ),
        ("protocol_version_incompatible", _) => format!(
            "{}; upgrade WhaleRein so the CLI, Host plugin, and Access share a supported protocol version (do not retry the same request)",
            error
        ),
        ("authority_override", _) => format!(
            "{}; built-in environment names cannot be removed or have their authority replaced. Choose a supported official environment or Standalone in the selected configuration",
            error
        ),
        ("security_error", _) => format!(
            "{}; if the Host identity or credentials were rebuilt, revoke this device and pair again (`whalerein device revoke --yes`, or `whalerein device forget --local-only --yes` when local keys are lost), then run `whalerein host connect --invite-stdin`",
            error
        ),
        _ => error.to_string(),
    };
    // A Core-produced uncertain result must use the CLI's `unknown` action
    // (`refresh`: reconcile the retained operation instead of retrying it).
    // Core's generic `UnknownResult.action()` is `retry`, which contradicts
    // the do-not-resend guidance every uncertain envelope carries. Other codes
    // keep Core's own action projection.
    let action = if code == "unknown" {
        error_action(&code)
    } else {
        error.action()
    };
    CliOutcome {
        command: command.name().to_owned(),
        data: None,
        error: Some(CliError {
            code,
            message,
            action: action.to_owned(),
            diagnostic_id: None,
            layer: Some(error.source_layer().to_owned()),
        }),
        human: String::new(),
        exit,
    }
}

/// Recovery command for reading a session's history again.
///
/// When dispatch resolved the target, rerun against that exact Host and the
/// resolved session id; otherwise keep the raw positional form.
fn history_recovery_hint(target: Option<&SessionKey>, session: &str) -> String {
    match target {
        Some(target) => format!(
            "whalerein session history {} --host {}",
            shell_quote(&target.session_id),
            shell_quote(&target.host_id)
        ),
        None => format!("whalerein session history {}", shell_quote(session)),
    }
}

/// Actionable guidance for one failed attachment download.
///
/// Every branch states whether a file was written. Retry language means a new
/// transfer from offset zero; integrity and interruption failures never resume
/// a partial transfer. The history hint re-reads the attachment row that owns
/// the opaque reference.
#[cfg_attr(not(test), allow(dead_code))]
fn download_failure_message(detail: &str, code: &str, session: &str) -> String {
    download_failure_message_for(detail, code, session, None)
}

fn download_failure_message_for(
    detail: &str,
    code: &str,
    session: &str,
    target: Option<&SessionKey>,
) -> String {
    let history = format!("`{}`", history_recovery_hint(target, session));
    let name_rejected = detail.contains("file name") || detail.contains("filename");
    match code {
        "unsupported_capability" => format!(
            "{detail}; this Host cannot read attachments. No bytes were read and no file was written. Upgrade the Host plugin or client (do not retry this request). Inspect the attachment row with {history}."
        ),
        "protocol_version_incompatible" => format!(
            "{detail}; the CLI and Host plugin do not share a supported protocol version, so no file was written. Upgrade both sides (do not retry this request). Inspect the attachment row with {history}."
        ),
        "unauthorized" | "forbidden" => format!(
            "{detail}; the Host rejected this attachment read and no file was written. Verify Device access with `whalerein status`, then inspect the attachment row with {history}."
        ),
        "payload_too_large" => format!(
            "{detail}; the attachment exceeds the effective download limit before transfer and no file was written. Raise the configured limit or choose another attachment. Inspect {history}."
        ),
        "rate_limited" => format!(
            "{detail}; the download concurrency or reservation budget is exhausted and no file was written. Wait for active downloads to finish, then run the same download command again for a fresh transfer. Inspect {history}."
        ),
        "timeout" => format!(
            "{detail}; the download deadline expired and no completed file was saved. Temporary data was removed. Run the same download command again to start a fresh transfer. Inspect {history}."
        ),
        "cancelled" => format!(
            "{detail}; no completed file was saved and temporary data was removed. Run the same download command again to start a fresh transfer."
        ),
        "payload_digest_mismatch" => format!(
            "{detail}; integrity verification failed and no completed file was saved. Temporary data was removed. Run the same download command again for a fresh transfer; if it fails again the stored attachment may be corrupt. Inspect {history}."
        ),
        "conflict" => format!(
            "{detail}; an existing file was preserved and nothing was replaced. Re-run with `--force` to replace it explicitly, or choose another `--to` directory."
        ),
        "invalid_argument" if name_rejected => format!(
            "{detail}; the Source-suggested name is not safe for a local file and no file was written. Pass an explicit safe name with `--name <NAME>` and retry the download. Inspect {history}."
        ),
        "invalid_argument" if detail.contains("destination") => format!(
            "{detail}; choose an existing destination directory with `--to <DIR>`. No file was written. Inspect {history}."
        ),
        "invalid_argument" => format!(
            "{detail}; verify the attachment reference, Host and session from the history save action, then retry. No file was written. Inspect {history}."
        ),
        "not_found" => format!(
            "{detail}; the attachment occurrence is no longer available. Refresh the attachment row with {history} and use its current save action."
        ),
        "internal" if detail.contains("free space") => format!(
            "{detail}; the destination has no free space. No completed file was saved and temporary data was removed. Free space, then run the same download command again for a fresh transfer."
        ),
        "internal" if detail.contains("not writable") => format!(
            "{detail}; the destination is not writable. Choose a writable directory with `--to <DIR>`; no completed file was saved and temporary data was removed."
        ),
        "security_error" => format!(
            "{detail}; the attachment scope did not match this Host or session and no file was written. Refresh the attachment row with {history} and retry its save action."
        ),
        _ => format!(
            "{detail}; no completed file was saved and temporary data was removed. Inspect the attachment row with {history} and retry the same download command for a fresh transfer."
        ),
    }
}

/// Escape one human-output field.
///
/// Titles, reasons and tool names are Host/Source data. A tab or newline would
/// break the tab-separated layout, a carriage return would overwrite the line,
/// and an ANSI sequence would inject terminal control. Control characters are
/// rendered as visible escapes; ANSI escape sequences are removed entirely so
/// piped and `--json` output never carries color.
pub fn sanitize_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => {
                // CSI: ESC '[' ... final byte 0x40-0x7E. OSC: ESC ']' ... BEL.
                match chars.next() {
                    Some('[') => {
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        let mut prev_esc = false;
                        for next in chars.by_ref() {
                            if next == '\u{7}' || (prev_esc && next == '\\') {
                                break;
                            }
                            prev_esc = next == '\u{1b}';
                        }
                    }
                    _ => {}
                }
            }
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            control if control.is_control() => {
                out.push_str(&format!("\\u{{{:x}}}", control as u32));
            }
            normal => out.push(normal),
        }
    }
    out
}

/// Terminal columns used by one character. East Asian wide characters take two
/// columns, so padding must not assume one char equals one column.
pub fn display_width(value: &str) -> usize {
    value.chars().map(char_width).sum()
}

fn char_width(character: char) -> usize {
    match character as u32 {
        0x1100..=0x115f
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// Pad a field to a display width instead of a byte or character count.
pub fn pad_cell(value: &str, width: usize) -> String {
    let mut text = value.to_owned();
    let padding = width.saturating_sub(display_width(value));
    text.extend(std::iter::repeat_n(' ', padding));
    text
}

/// The outcome of refreshing one Host connection: the snapshot Core holds
/// (live when the probe succeeded, last-known when it did not) plus the probe
/// failure code. `(None, None)` means the Host was neither probed nor ever
/// connected.
pub type HostConnectionObservation = (Option<ConnectionSnapshot>, Option<&'static str>);

/// Verified or last-known connection facts for `host status`.
pub fn host_connection_data(observation: &HostConnectionObservation) -> Value {
    match observation {
        (Some(snapshot), None) => json!({
            "state": snapshot.state.as_str(),
            "code": snapshot.code.clone(),
            "since_unix_ms": snapshot.since_unix_ms,
            "observed": "live",
        }),
        (Some(snapshot), Some(probe_code)) => json!({
            "state": snapshot.state.as_str(),
            "code": snapshot.code.clone().unwrap_or_else(|| (*probe_code).to_owned()),
            "since_unix_ms": snapshot.since_unix_ms,
            "observed": "last_known",
        }),
        (None, Some(probe_code)) => json!({
            "state": "unavailable",
            "code": probe_code,
            "since_unix_ms": null,
            "observed": "unavailable",
        }),
        (None, None) => json!({
            "state": "unknown",
            "code": null,
            "since_unix_ms": null,
            "observed": "unknown",
        }),
    }
}

/// Human form of [`host_connection_data`]. A snapshot that a failed probe could
/// not refresh is labelled `last known` so it is never mistaken for live.
pub fn render_host_connection(observation: &HostConnectionObservation) -> String {
    match observation {
        (Some(snapshot), probe_code) => {
            let mut line = if probe_code.is_some() {
                format!("last known {}", snapshot.state.as_str())
            } else {
                snapshot.state.as_str().to_owned()
            };
            if let Some(code) = snapshot.code.as_deref().or(*probe_code) {
                line.push_str(&format!(" ({})", sanitize_field(code)));
            }
            line
        }
        (None, Some(probe_code)) => format!("unavailable ({})", sanitize_field(probe_code)),
        (None, None) => "unknown".into(),
    }
}

/// One Host's authoritative connection observation.
pub fn render_host_status(host_id: &str, observation: &HostConnectionObservation) -> String {
    format!(
        "Host: {}\nConnection: {}\n",
        sanitize_field(host_id),
        render_host_connection(observation)
    )
}

pub fn render_hosts(hosts: &[HostInfo]) -> String {
    if hosts.is_empty() {
        return "No authorized hosts. Pair one with `whalerein host connect --invite-stdin`.\n"
            .into();
    }
    let mut out = String::from(HOST_HEADERS);
    for host in hosts {
        out.push_str(&render_host_row(
            &host.host_id,
            &host.display_name,
            if host.online { "online" } else { "offline" },
            host.agent_count,
            host.connected_clients,
            host.summary_observed_at_unix_ms,
            host.summary_stale,
        ));
    }
    out
}

fn directory_status(host: &AccountHost) -> &'static str {
    match (host.observation.as_str(), host.enrollment_state.as_str()) {
        ("missing", _) => "not enrolled",
        ("known", "enrollment_pending") => "enrollment pending",
        ("known", "enrollment_disabled") => "disabled",
        ("known", _) if host.presence == "unavailable" => "status unavailable",
        ("known", _) if host.enrolled && host.online => "online",
        ("known", _) if host.enrolled => "offline",
        _ => "status unavailable",
    }
}

const HOST_HEADERS: &str = "NAME\tHOST ID\tPRESENCE\tAGENTS\tCLIENTS\tLAST SEEN\n";
const CLOUD_HOST_HEADERS: &str =
    "NAME\tHOST ID\tPRESENCE\tDEVICE ACCESS\tAGENTS\tCLIENTS\tLAST SEEN\n";

fn render_host_row(
    id: &str,
    name: &str,
    state: &str,
    agents: u32,
    clients: u32,
    observed_at: i64,
    stale: bool,
) -> String {
    let mut row = vec![sanitize_field(name), sanitize_field(id), state.into()];
    row.extend(host_observation(agents, clients, observed_at, stale));
    row.join("\t") + "\n"
}

fn host_observation(agents: u32, clients: u32, observed_at: i64, stale: bool) -> [String; 3] {
    if observed_at <= 0 {
        return ["–".into(), "–".into(), "unknown".into()];
    }
    let marker = if stale { " (stale)" } else { "" };
    [
        agents.to_string(),
        clients.to_string(),
        format!("{}{marker}", relative_time(observed_at)),
    ]
}

pub(crate) fn relative_time(unix_ms: i64) -> String {
    let Ok(seconds) = u64::try_from(unix_ms / 1_000) else {
        return "unknown".into();
    };
    if unix_ms <= 0 {
        return "unknown".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let duration = now.abs_diff(seconds);
    if duration < 60 && seconds <= now {
        return "just now".into();
    }
    let (amount, unit) = match duration {
        0..=59 => (duration, "s"),
        60..=3599 => (duration / 60, "m"),
        3600..=86399 => (duration / 3600, "h"),
        _ => (duration / 86400, "d"),
    };
    if seconds > now {
        format!("in {amount}{unit}")
    } else {
        format!("{amount}{unit} ago")
    }
}

/// Render directory presence and this installation's grant independently.
pub fn render_account_hosts(hosts: &[AccountHost]) -> String {
    if hosts.is_empty() {
        return "No computers registered to this Cloud workspace. Open WhaleRein Hub and sign in.\n".into();
    }
    let mut out = String::from(CLOUD_HOST_HEADERS);
    for host in hosts {
        let access = match host.device_access.as_str() {
            "ready" => "paired",
            "absent" => "needs pairing",
            "pending" => "pairing pending",
            "revocation_pending" => "revocation pending",
            "revoked" => "revoked",
            _ => "unavailable",
        };
        let mut row = vec![
            sanitize_field(&host.display_name),
            sanitize_field(&host.host_id),
            directory_status(host).into(),
            access.into(),
        ];
        row.extend(host_observation(
            host.agent_count,
            host.connected_clients,
            host.summary_observed_at_unix_ms,
            host.summary_stale,
        ));
        out.push_str(&row.join("\t"));
        out.push('\n');
    }
    out
}

pub fn account_hosts_data(hosts: &[AccountHost]) -> Value {
    json!({ "hosts": hosts })
}

pub fn hosts_data(hosts: &[HostInfo]) -> Value {
    json!({ "hosts": hosts })
}

/// Hide sessions the source reports as archived unless the caller asks for the
/// complete list with `--all`.
pub fn retain_visible_sessions(list: &mut SessionList, all: bool) {
    if !all {
        list.sessions.retain(|session| !session.archived);
    }
}

/// Apply `--active` or `--attention` filtering before display truncation.
pub fn filter_sessions_by_state(list: &mut SessionList, active: bool, attention: bool) {
    if active {
        list.sessions
            .retain(|session| session.running || session.needs_confirmation);
    } else if attention {
        list.sessions.retain(|session| session.needs_confirmation);
    }
}

pub fn render_agents(host_id: &str, agents: &[whalerein_core::api::SourceInstance]) -> String {
    use std::fmt::Write;

    if agents.is_empty() {
        return "No Agents are shared with this device.\n".into();
    }
    let mut out = format!(
        "Host: {}\nNAME\tPRODUCT\tSTATUS\tSESSIONS\tCLIENTS\tAGENT ID\n",
        sanitize_field(host_id)
    );
    for agent in agents {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            sanitize_field(&agent.name),
            sanitize_field(&agent.product),
            sanitize_field(&agent.status),
            agent.sessions,
            agent.clients,
            sanitize_field(&agent.agent_id),
        );
    }
    out
}

pub fn render_agent(host_id: &str, agent: &whalerein_core::api::SourceInstance) -> String {
    format!(
        "Host {}\nName {}\nAgent ID {}\nCurrent incarnation {}\nProduct {}\nProfile {}\nStatus {}\nSessions {}\nClients {}\nCapabilities {}\n",
        sanitize_field(host_id),
        sanitize_field(&agent.name),
        sanitize_field(&agent.agent_id),
        sanitize_field(agent.current_instance_id.as_deref().unwrap_or("–")),
        sanitize_field(&agent.product),
        sanitize_field(&agent.profile),
        sanitize_field(&agent.status),
        agent.sessions,
        agent.clients,
        source_capability_summary(&agent.capabilities),
    )
}

/// Installed capabilities of one source instance, in a bounded display form.
///
/// This is presentation only. Advertising a capability never grants a right.
fn source_capability_summary(capabilities: &whalerein_core::api::SessionCapabilities) -> String {
    let mut names = Vec::new();
    for (enabled, name) in [
        (capabilities.history, "history"),
        (capabilities.live_text, "live-text"),
        (capabilities.live_reasoning, "live-reasoning"),
        (capabilities.tool_activity, "tool-activity"),
        (capabilities.approvals, "approvals"),
        (capabilities.interrupt, "interrupt"),
        (capabilities.model_selection, "model-selection"),
        (capabilities.questions_read, "questions"),
        (capabilities.pending_queue_read, "queue"),
        (capabilities.session_fork, "fork"),
        (capabilities.attachments, "attachments"),
    ] {
        if enabled {
            names.push(name);
        }
    }
    if names.is_empty() {
        "none".into()
    } else {
        names.join(",")
    }
}

pub fn render_sessions(
    list: &SessionList,
    total: usize,
    catalog: Option<&whalerein_core::api::SourceCatalog>,
) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    if list.source == "cache" {
        out.push_str("Showing saved sessions. The Host could not refresh this list.\n");
    } else if !list.complete {
        out.push_str("Some Agents could not refresh. The list may be incomplete.\n");
    }
    if total == 0 {
        out.push_str("No matching sessions. Run `whalerein session create` to start one.\n");
        return out;
    }
    out.push_str("TITLE\tAGENT\tSTATUS\tUPDATED\tSESSION ID\n");
    for session in &list.sessions {
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            session_title(session),
            session_agent(session, catalog),
            session_status(session),
            relative_time(session.updated_at_unix_ms),
            sanitize_field(&session.session_id),
        );
    }
    if list.sessions.len() < total {
        let _ = writeln!(
            out,
            "Showing {} of {total}. Use --search TITLE or --limit {total}.",
            list.sessions.len()
        );
    }
    out
}

fn session_title(session: &whalerein_core::api::SessionSummary) -> String {
    if session.title.trim().is_empty() {
        "Untitled".into()
    } else {
        sanitize_field(&session.title)
    }
}

fn session_agent(
    session: &whalerein_core::api::SessionSummary,
    catalog: Option<&whalerein_core::api::SourceCatalog>,
) -> String {
    if session.instance_id.is_empty() {
        return "unknown".into();
    }
    let label = catalog
        .and_then(|catalog| catalog.instance(&session.instance_id))
        .filter(|agent| !agent.name.trim().is_empty())
        .map_or(session.instance_id.as_str(), |agent| agent.name.as_str());
    sanitize_field(label)
}

fn session_status(session: &whalerein_core::api::SessionSummary) -> &'static str {
    match (session.archived, session.agent_available, session.running) {
        (true, _, _) => "archived",
        (_, false, _) => "agent offline",
        (_, _, true) => "running",
        _ => "idle",
    }
}

pub fn render_session_details(
    session: &whalerein_core::api::SessionSummary,
    cached: bool,
    catalog: Option<&whalerein_core::api::SourceCatalog>,
) -> String {
    let cache_notice = if cached {
        " (last known)\nSource: local cache"
    } else {
        ""
    };
    format!(
        "{}\nSession ID: {}\nAgent: {}\nStatus: {}{cache_notice}\nUpdated: {}\nQueued messages: {}\nWorking directory: {}\n",
        session_title(session),
        sanitize_field(&session.session_id),
        session_agent(session, catalog),
        session_status(session),
        relative_time(session.updated_at_unix_ms),
        session.queued_prompts,
        sanitize_field(&session.cwd),
    )
}

pub fn sessions_data(host_id: &str, list: &SessionList) -> Value {
    json!({
        "host_id": host_id,
        "source": list.source,
        "complete": list.complete,
        "sessions": list.sessions,
    })
}

pub fn render_command(handle: &CommandHandle) -> String {
    let mut out = format!(
        "request: {}\ncommand: {}\nstatus: {}\n",
        sanitize_field(&handle.request_id),
        sanitize_field(&handle.command_id),
        handle.status.as_str()
    );
    if let Some(message_id) = &handle.message_id {
        out.push_str(&format!("legacy receipt: {}\n", sanitize_field(message_id)));
    }
    if let Some(receipt) = &handle.model_selection {
        if let Some(selection) = &receipt.selected {
            out.push_str(&format!(
                "provider: {}\nmodel: {}\n",
                sanitize_field(&selection.provider),
                sanitize_field(&selection.model)
            ));
            if let Some(effort) = &selection.effort {
                out.push_str(&format!("effort: {}\n", sanitize_field(effort)));
            }
        }
        out.push_str(&format!(
            "effect: {}\ndefault persistence: {}\n",
            sanitize_field(&receipt.effect_scope),
            sanitize_field(&receipt.default_persistence)
        ));
        // QMQ-15: the source default is unconfirmed on purpose. Tell the user
        // whether a retry is meaningful instead of leaving them to guess.
        out.push_str(
            "The session records this selection. Source-default persistence is unconfirmed: do not resend the command; verify with `whalerein session model get <session-id>` after the next turn. If `whalerein session models` lists a provider failure, retry only after that provider recovers.\n",
        );
    }
    if let Some(delivery_id) = &handle.delivery_id {
        out.push_str(&format!("delivery: {}\n", sanitize_field(delivery_id)));
    }
    if let Some(receipt) = &handle.question_receipt {
        out.push_str(&format!(
            "question: {}\nquestion outcome: {}\n",
            sanitize_field(&receipt.batch_id),
            sanitize_field(&receipt.phase)
        ));
    }
    if let Some(receipt) = &handle.lifecycle_receipt {
        out.push_str(&format!(
            "operation: {}\ndisposition: {}\n",
            sanitize_field(&receipt.operation),
            sanitize_field(&receipt.disposition)
        ));
        if !receipt.session_id.is_empty() {
            out.push_str(&format!(
                "session: {}\n",
                sanitize_field(&receipt.session_id)
            ));
        }
        if let Some(parent) = &receipt.parent_session_id {
            out.push_str(&format!("parent: {}\n", sanitize_field(parent)));
        }
        if let Some(phase) = &receipt.phase {
            out.push_str(&format!("phase: {}\n", sanitize_field(phase)));
        }
        if let Some(code) = &receipt.warning_code {
            out.push_str(&format!("warning: {}\n", sanitize_field(code)));
        }
        if let Some(reason) = &receipt.reason_code {
            out.push_str(&format!("reason: {}\n", sanitize_field(reason)));
        }
        if receipt.retryable {
            out.push_str("retryable: yes\n");
        }
        if let Some(id) = &receipt.operation_id {
            out.push_str(&format!("operation id: {}\n", sanitize_field(id)));
        }
        if let Some(mode) = &receipt.reconcile_mode {
            out.push_str(&format!("reconcile: {}", sanitize_field(mode)));
            if let Some(key) = &receipt.reconcile_key {
                out.push_str(&format!(" {}", sanitize_field(key)));
            }
            out.push('\n');
        }
    }
    out
}

/// Human rendering for the four lifecycle dispositions. UNKNOWN never claims
/// that a session was or was not created; FAILED never prints identity.
pub fn render_lifecycle_outcome(handle: &CommandHandle) -> Option<String> {
    let receipt = handle.lifecycle_receipt.as_ref()?;
    let subject = if receipt.operation == "fork" {
        "Child session"
    } else {
        "Session"
    };
    match receipt.disposition.as_str() {
        "READY" => Some(if receipt.session_id.is_empty() {
            "Operation completed.\n".to_owned()
        } else {
            format!(
                "{subject} {} is ready.\n",
                sanitize_field(&receipt.session_id)
            )
        }),
        "READY_WITH_WARNING" => {
            let warning = receipt
                .warning_code
                .as_deref()
                .unwrap_or("workspace attach incomplete");
            Some(format!(
                "{subject} {} exists, with a warning: {}.\nThe session was created; do not retry or delete it.\n",
                sanitize_field(&receipt.session_id),
                sanitize_field(warning)
            ))
        }
        "FAILED" => {
            let reason = receipt.reason_code.as_deref().unwrap_or("FAILED");
            Some(format!(
                "Operation failed before any native effect.\nreason: {}\nretryable: {}\n",
                sanitize_field(reason),
                if receipt.retryable { "yes" } else { "no" }
            ))
        }
        "UNKNOWN" => {
            let mut text = String::from(
                "Outcome unknown: this operation may have happened. The session may or may not exist.\nDo not retry automatically.\n",
            );
            if let Some(id) = &receipt.operation_id {
                text.push_str(&format!("operation id: {}\n", sanitize_field(id)));
            }
            if let Some(mode) = &receipt.reconcile_mode {
                text.push_str(&format!("reconcile: {}", sanitize_field(mode)));
                if let Some(key) = &receipt.reconcile_key {
                    text.push_str(&format!(" {}", sanitize_field(key)));
                }
                text.push('\n');
            }
            text.push_str(&format!(
                "Reconcile with: whalerein operation recover {}\n",
                sanitize_field(&handle.request_id)
            ));
            Some(text)
        }
        _ => None,
    }
}

/// FAILED is a usable, retryable decision; UNKNOWN requires reconciliation and
/// must not look like success to a script.
pub fn lifecycle_exit_code(handle: &CommandHandle) -> u8 {
    let Some(receipt) = &handle.lifecycle_receipt else {
        return 0;
    };
    match receipt.disposition.as_str() {
        "FAILED" => match receipt.reason_code.as_deref() {
            Some(reason) => lifecycle_reason_exit_code(reason),
            None => 5,
        },
        "UNKNOWN" => 7,
        _ => 0,
    }
}

pub fn lifecycle_error_code(handle: &CommandHandle) -> &'static str {
    match handle
        .lifecycle_receipt
        .as_ref()
        .map(|receipt| receipt.disposition.as_str())
    {
        Some("FAILED") => handle
            .lifecycle_receipt
            .as_ref()
            .and_then(|receipt| lifecycle_reason_error_code(receipt.reason_code.as_deref()?))
            .unwrap_or("operation_failed"),
        Some("UNKNOWN") => "unknown",
        _ => "internal",
    }
}

/// Wire error name for a lifecycle `reason_code`, so the envelope's `code` and
/// `exit` agree. Reasons without a wire code keep the CLI-level
/// `operation_failed` name and their phase exit code.
pub fn lifecycle_reason_error_code(reason_code: &str) -> Option<&'static str> {
    lifecycle_reason_classification(reason_code).0
}

pub fn command_data(handle: &CommandHandle) -> Value {
    let mut value = json!({
        "request_id": handle.request_id,
        "command_id": handle.command_id,
        "status": handle.status.as_str(),
        "message_id": handle.message_id,
        "delivery_id": handle.delivery_id,
        "question_receipt": handle.question_receipt,
    });
    if let Some(receipt) = &handle.model_selection {
        value["model_selection"] = json!(receipt);
    }
    if let Some(receipt) = &handle.lifecycle_receipt {
        value["lifecycle_receipt"] = json!(receipt);
    }
    value
}

/// Human preview of the one captured diagnostic document.
///
/// The bounded summary is rendered by Core from the captured bytes; the CLI
/// never builds a second report.
pub fn render_snapshot(snapshot: &DiagnosticsSnapshot) -> String {
    let mut out = snapshot.summary.clone();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Stable JSON data for `doctor`: the captured report facts plus every other
/// captured top-level section (versions, Host rows, metrics, last failure and
/// the field/redaction manifest). It is derived from the captured text, not
/// live state. Every included value comes from the already-redacted capture.
pub fn snapshot_data(snapshot: &DiagnosticsSnapshot) -> Value {
    let document: Value = serde_json::from_str(&snapshot.text).unwrap_or_else(|_| json!({}));
    let mut data = document
        .get("report")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    for section in [
        "core_version",
        "protocol_version",
        "hosts",
        "metrics",
        "last_failure",
        "fields",
        "redactions",
    ] {
        if let Some(value) = document.get(section) {
            data[section] = value.clone();
        }
    }
    data["capture_id"] = json!(snapshot.capture_id);
    data["captured_at_unix_ms"] = json!(snapshot.capture_time_unix_ms);
    if let Some(warning) = document.get("cache_warning").and_then(Value::as_str) {
        data["cache_warning"] = json!(warning);
    }
    data
}

pub fn render_manifest(manifest: &ExportManifest) -> String {
    let mut out = String::from("Diagnostic export fields:\n");
    for field in &manifest.fields {
        out.push_str(&format!("  - {}\n", sanitize_field(field)));
    }
    out.push_str("Never included:\n");
    for redaction in &manifest.redactions {
        out.push_str(&format!("  - {}\n", sanitize_field(redaction)));
    }
    out.push_str(&format!(
        "Written to {} ({} bytes)\n",
        sanitize_field(&manifest.path),
        manifest.bytes
    ));
    out
}

pub fn manifest_data(manifest: &ExportManifest) -> Value {
    serde_json::to_value(manifest).unwrap_or_else(|_| json!({}))
}

fn render_model_choice(label: &str, choice: &Option<whalerein_core::api::ModelChoice>) -> String {
    match choice {
        Some(choice) => {
            let effort = choice
                .effort
                .as_deref()
                .map(|effort| format!(" effort={}", sanitize_field(effort)))
                .unwrap_or_default();
            format!(
                "{label}: {} {}{effort}\n",
                sanitize_field(&choice.provider),
                sanitize_field(&choice.model)
            )
        }
        None => format!("{label}: (none)\n"),
    }
}

/// Human model catalog. Provider failures are their own actionable lines;
/// a complete-but-empty catalog is not printed as `[]`.
pub fn render_models(catalog: &ModelCatalog) -> String {
    if catalog.groups.is_empty() && catalog.failures.is_empty() {
        return "No models advertised. Check the Host runtime compatibility or retry after it reconnects.\n".into();
    }
    let mut out = render_model_choice("default", &catalog.default_selection);
    let width = catalog
        .groups
        .iter()
        .flat_map(|group| group.models.iter())
        .map(|model| display_width(&sanitize_field(&model.id)))
        .max()
        .unwrap_or(0)
        .max("MODEL".len());
    out.push_str(&format!(
        "{}\t{}\tEFFORT\n",
        pad_cell("MODEL", width),
        "PROVIDER"
    ));
    for group in &catalog.groups {
        for model in &group.models {
            let effort = if model.default_effort.is_empty() {
                String::new()
            } else {
                format!("default={}", sanitize_field(&model.default_effort))
            };
            out.push_str(&format!(
                "{}\t{}\t{}\n",
                pad_cell(&sanitize_field(&model.id), width),
                sanitize_field(&group.id),
                effort
            ));
        }
    }
    for failure in &catalog.failures {
        out.push_str(&format!(
            "provider {} unavailable ({}); retry after the provider recovers.\n",
            sanitize_field(&failure.id),
            sanitize_field(&failure.code)
        ));
    }
    if !catalog.complete {
        out.push_str("Catalog is incomplete; some providers did not answer.\n");
    }
    out
}

/// Human session-model projection. Unknown pending state is stated explicitly.
pub fn render_session_model(model: &SessionModel) -> String {
    let mut out = render_model_choice("next", &model.next);
    out.push_str(&render_model_choice("last used", &model.last_used));
    out.push_str(&render_model_choice(
        "source default",
        &model.default_selection,
    ));
    if model.default_is_fallback {
        out.push_str("The source default is a fallback, not a recorded choice.\n");
    }
    if !model.pending_known {
        out.push_str("A pending selection cannot be proven for this session.\n");
    } else if model.pending.is_some() {
        out.push_str(&render_model_choice("pending", &model.pending));
    }
    if !model.pending_known && model.pending.is_none() && model.next.is_none() {
        out.push_str("Select one with `whalerein session model set <session-id> --provider <provider> --model <model>`.\n");
    }
    out
}

/// Human pending-queue projection.
pub fn render_queue(queue: &PendingQueue) -> String {
    if !queue.available {
        return format!(
            "Queue unavailable for session {}. The session may be cold; start it or retry.\n",
            sanitize_field(&queue.session_id)
        );
    }
    if queue.items.is_empty() {
        return "No queued prompts. Send one while a turn is running to queue it.\n".into();
    }
    let mut out = String::from("ITEM\tPLACEMENT\tACTIONS\tPREVIEW\n");
    for item in &queue.items {
        // The typed queue item is public through JSON only; read its own
        // normalized shape instead of depending on an unexported enum.
        let value = serde_json::to_value(item).unwrap_or(Value::Null);
        let preview = value["blocks"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .map(|block| match block["type"].as_str().unwrap_or_default() {
                        "text" => sanitize_field(block["text"].as_str().unwrap_or_default()),
                        "attachment" => format!(
                            "[attachment {} {}]",
                            sanitize_field(block["name"].as_str().unwrap_or_default()),
                            sanitize_field(block["media_type"].as_str().unwrap_or_default())
                        ),
                        _ => "[unavailable]".to_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            sanitize_field(value["item_id"].as_str().unwrap_or_default()),
            sanitize_field(value["placement"].as_str().unwrap_or_default()),
            sanitize_field(
                value["actions"]
                    .as_array()
                    .map(|actions| {
                        actions
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default()
                    .as_str()
            ),
            preview
        ));
    }
    if queue.running {
        out.push_str("A turn is running; queued items are delivered in placement order.\n");
    }
    out
}

/// Human pending-question projection.
pub fn render_questions(page: &QuestionPageInfo, host: &str) -> String {
    if page.batches.is_empty() {
        let mut out = String::from(
            "No pending questions. Re-run `whalerein session question list <session-id>` after the Agent asks one.\n",
        );
        if !page.next_cursor.is_empty() {
            out.push_str(&format!(
                "More batches exist; continue with --cursor {}.\n",
                sanitize_field(&page.next_cursor)
            ));
        }
        return out;
    }
    let mut out = String::new();
    for batch in &page.batches {
        out.push_str(&format!(
            "batch {} phase={} version={} answerable={} questions={}\n",
            sanitize_field(&batch.batch_id),
            sanitize_field(&batch.phase),
            batch.version,
            if batch.answerable { "yes" } else { "no" },
            batch.questions.len()
        ));
        for question in &batch.questions {
            out.push_str(&render_question_item(question));
        }
        if batch.answerable && !batch.content_unavailable {
            out.push_str(&format!(
                "  Answer: whalerein session question answer {} {} --host {}\n",
                shell_quote(&batch.session_id),
                shell_quote(&batch.batch_id),
                shell_quote(host),
            ));
        }
        if batch.content_unavailable {
            out.push_str("  question content is unavailable; refresh before answering.\n");
        }
    }
    if !page.next_cursor.is_empty() {
        out.push_str(&format!(
            "Continue with --cursor {}.\n",
            sanitize_field(&page.next_cursor)
        ));
    }
    out
}

pub(crate) fn render_question_item(question: &whalerein_core::api::QuestionItemInfo) -> String {
    use std::fmt::Write;

    let mut out = format!(
        "  {}{}\n",
        sanitize_field(&question.question),
        if question.multi_select {
            " (choose multiple)"
        } else {
            ""
        }
    );
    if let Some(detail) = &question.detail {
        let _ = writeln!(out, "    {}", sanitize_field(detail));
    }
    for (index, option) in question.options.iter().enumerate() {
        let description = option
            .description
            .as_deref()
            .map_or_else(String::new, |text| format!(" — {}", sanitize_field(text)));
        let _ = writeln!(
            out,
            "    {}. {}{description}",
            index + 1,
            sanitize_field(&option.label)
        );
    }
    out
}

/// Human pairing history. Redacted identities only; no token is ever shown.
pub fn render_pairing_history(records: &[PairingHistoryRecord]) -> String {
    if records.is_empty() {
        return "No retained pairing records. There is nothing to review here; pair with `whalerein host connect --invite-stdin`.\n".into();
    }
    let mut out = String::from("CLAIM\tHOST\tSTATUS\tFINGERPRINT\n");
    for record in records {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            sanitize_field(&record.claim_id),
            sanitize_field(&record.host_id),
            sanitize_field(&record.status),
            sanitize_field(&record.fingerprint)
        ));
    }
    out.push_str("Records marked unconfirmed_revoked require manual verification and cannot resubmit the original pairing.\n");
    out
}

/// Render only the typed normalized view. Native event JSON is never available.
///
/// A hidden reasoning preview returns `None` so default JSON cannot carry it.
pub fn tail_event_json(update: &ViewUpdate, show_reasoning: bool) -> Option<Value> {
    let event = match update {
        ViewUpdate::Preview {
            attempt,
            block_id,
            kind,
            text,
            replace,
            incomplete,
        } => {
            if *kind == BlockKind::Reasoning && !show_reasoning {
                return None;
            }
            json!({"type":"preview","attempt_id":attempt.attempt_id,"live_epoch":attempt.live_epoch,"block_id":block_id,"kind":kind.as_str_name(),"text":text,"replace":replace,"incomplete":incomplete})
        }
        ViewUpdate::Message {
            message,
            origin,
            preview_prefix,
        } => {
            let blocks: Vec<Value> = message
                .blocks
                .iter()
                .filter_map(|block| content_block_json(block, show_reasoning))
                .collect();
            json!({
                "type": "message",
                "message_id": message.message_id,
                "role": message.role.as_str_name(),
                "blocks": blocks,
                "authored_at_unix_ms": message.authored_at_unix_ms,
                "origin": origin.as_ref().map(|attempt| json!({
                    "live_epoch": attempt.live_epoch,
                    "attempt_id": attempt.attempt_id,
                })),
                "preview_prefix": preview_prefix.map(|prefix| json!({
                    "text_bytes": prefix.text_bytes,
                    "reasoning_bytes": prefix.reasoning_bytes,
                })),
            })
        }
        ViewUpdate::ToolActivity(activity) => {
            let mut value = tool_activity_json(activity);
            value["type"] = json!("tool_activity");
            value
        }
        ViewUpdate::AttemptEnded { attempt, outcome } => {
            json!({"type":"attempt_ended","attempt_id":attempt.attempt_id,"live_epoch":attempt.live_epoch,"outcome":outcome.as_str_name()})
        }
        ViewUpdate::State(state) => {
            let approvals: Vec<Value> = state.approvals.iter().map(|approval| json!({"approval_id":approval.approval_id,"session_id":approval.session_id,"tool_name":approval.tool_name,"call_id":approval.call_id,"reason":approval.reason,"digest":hex::encode(&approval.digest),"version":approval.version,"expires_at_unix_ms":approval.expires_at_unix_ms,"state":approval.state.as_str_name(),"review_action":approval.review_action,"review_target":approval.review_target,"review_impact":approval.review_impact,"review_availability":review_token(&approval.review_availability)})).collect();
            json!({"type":"state","run_phase":state.run_phase.as_str_name(),"projection_id":state.projection_id,"approvals":approvals})
        }
        ViewUpdate::Reset => json!({"type":"reset"}),
    };
    Some(json!({"schema":"whalerein/client/v1","command":"session.watch","data":{"event":event}}))
}

/// Formatting owns terminal boundaries only; Core owns preview ordering and completion.
#[derive(Default)]
pub struct TailRenderer {
    line_open: bool,
    attempt: Option<AttemptRef>,
    block: Option<String>,
    kind: Option<BlockKind>,
    last_state: Option<String>,
    show_reasoning: bool,
}
impl TailRenderer {
    pub fn new(show_reasoning: bool) -> Self {
        Self {
            show_reasoning,
            ..Self::default()
        }
    }

    pub fn render(&mut self, update: &ViewUpdate) -> String {
        match update {
            ViewUpdate::Preview {
                attempt,
                block_id,
                kind,
                text,
                replace,
                ..
            } => {
                if *kind == BlockKind::Reasoning && !self.show_reasoning {
                    // Hidden reasoning is presentation-only: it must not open a
                    // line, terminate a previous one, or complete `--once`.
                    return String::new();
                }
                if text.is_empty() {
                    return String::new();
                }
                let label = if *kind == BlockKind::Reasoning {
                    "reasoning"
                } else {
                    "answer"
                };
                if *replace {
                    // A snapshot is a complete observation of this block, even
                    // if every byte was already shown in preview deltas.
                    return format!("{}[snapshot: {label}] {text}\n", self.finish_line());
                }
                let continuation = self.line_open
                    && self.attempt.as_ref() == Some(attempt)
                    && self.block.as_deref() == Some(block_id.as_str())
                    && self.kind == Some(*kind);
                let marker = if continuation {
                    String::new()
                } else {
                    format!("{}[preview: {label}] ", self.finish_line())
                };
                self.attempt = Some(attempt.clone());
                self.block = Some(block_id.clone());
                self.kind = Some(*kind);
                self.line_open = true;
                format!("{marker}{text}")
            }
            ViewUpdate::Message {
                message,
                preview_prefix,
                ..
            } => {
                let prefix = self.finish_line();
                self.attempt = None;
                self.block = None;
                self.kind = None;
                let body = render_message_blocks(message, *preview_prefix, self.show_reasoning);
                let role = message.role.as_str_name();
                if body.is_empty() {
                    format!("{prefix}[committed: {role}]\n")
                } else {
                    format!("{prefix}[committed: {role}] {body}\n")
                }
            }
            ViewUpdate::ToolActivity(activity) => {
                let prefix = self.finish_line();
                format!("{prefix}{}\n", render_tool_activity(activity))
            }
            ViewUpdate::State(state) => {
                let phase = state.run_phase;
                let mut line = format!("[state] {}", run_phase_label(phase));
                if !state.approvals.is_empty() {
                    let tools: Vec<String> = state
                        .approvals
                        .iter()
                        .map(|approval| sanitize_field(&approval.tool_name))
                        .collect();
                    line.push_str(&format!(
                        " input-required: approval for {}",
                        tools.join(", ")
                    ));
                }
                if self.last_state.as_deref() == Some(line.as_str()) {
                    return String::new();
                }
                self.last_state = Some(line.clone());
                let prefix = self.finish_line();
                format!("{prefix}{line}\n")
            }
            ViewUpdate::Reset => {
                self.attempt = None;
                self.block = None;
                self.kind = None;
                self.finish_line()
            }
            ViewUpdate::AttemptEnded { outcome, .. } if *outcome != AttemptOutcome::Committed => {
                self.attempt = None;
                self.block = None;
                self.kind = None;
                let prefix = self.finish_line();
                let label = attempt_outcome_label(*outcome);
                format!("{prefix}[attempt {label}]\n")
            }
            _ => String::new(),
        }
    }
    pub fn finish_line(&mut self) -> String {
        if std::mem::take(&mut self.line_open) {
            "\n".into()
        } else {
            String::new()
        }
    }
}
fn run_phase_label(phase: RunPhase) -> &'static str {
    match phase {
        RunPhase::Idle => "idle",
        RunPhase::Running => "running",
        RunPhase::Stopping => "stopping",
        RunPhase::SourceUnavailable => "source-unavailable",
        RunPhase::Unspecified => "unspecified",
    }
}

/// True when an update carries user-visible content under the presentation
/// policy. State/reset metadata and hidden reasoning never finish `--once`.
pub fn is_tail_output(update: &ViewUpdate, show_reasoning: bool) -> bool {
    match update {
        ViewUpdate::Message { message, .. } => {
            message.blocks.iter().any(|block| match &block.content {
                Some(content_block::Content::Text(text)) => !text.text.is_empty(),
                Some(content_block::Content::Reasoning(reasoning)) => {
                    show_reasoning && !reasoning.text.is_empty()
                }
                Some(content_block::Content::ToolActivity(_))
                | Some(content_block::Content::Attachment(_))
                | Some(content_block::Content::Notice(_)) => true,
                None => false,
            })
        }
        ViewUpdate::Preview { kind, text, .. } => {
            !text.is_empty() && (*kind != BlockKind::Reasoning || show_reasoning)
        }
        // An interrupted/abandoned turn is the only output of that attempt:
        // `tail --once` must surface it instead of timing out silently.
        ViewUpdate::AttemptEnded { outcome, .. } => *outcome != AttemptOutcome::Committed,
        _ => false,
    }
}

pub fn render_pair(outcome: &whalerein_core::api::PairingOutcome) -> String {
    format!(
        "Paired host {} as device {}\nFingerprint: {}\n",
        sanitize_field(&outcome.host_id),
        sanitize_field(&outcome.device_id),
        sanitize_field(&outcome.fingerprint)
    )
}
/// JSON data for one approval read.
///
/// The nested `ApprovalInfo` carries the wire `APPROVAL_STATE_*` /
/// `APPROVAL_DECISION_*` names, exactly like the `tail` state JSON, so a
/// script uses one vocabulary for both read paths.
pub fn approval_data(approval: &whalerein_core::api::ApprovalInfo) -> Value {
    json!({ "approval": approval })
}

/// Canonical lowercase review availability for display.
///
/// An absent or unrecognized token fails closed as `unavailable`; the CLI must
/// never present an approval as fully reviewed without Host-supplied facts.
fn review_availability_label(approval: &whalerein_core::api::ApprovalInfo) -> &'static str {
    review_token(&approval.review_availability)
}

/// Normalize one review availability string for display.
fn review_token(value: &str) -> &'static str {
    match value {
        "complete" => "complete",
        "incomplete" => "incomplete",
        _ => "unavailable",
    }
}

/// Whether the approval carries complete, non-empty review facts.
///
/// The availability token alone is not enough: a `complete` token with an
/// empty essential fact would otherwise let the CLI imply a full review.
/// This predicate only decides whether the human rendering states a
/// limitation; it never blocks a resolution.
pub(crate) fn review_is_complete(approval: &whalerein_core::api::ApprovalInfo) -> bool {
    review_availability_label(approval) == "complete"
        && !approval.review_action.trim().is_empty()
        && !approval.review_target.trim().is_empty()
        && !approval.review_impact.trim().is_empty()
}

/// Explicit limitation for a review the Host did not establish completely.
fn review_limitation(approval: &whalerein_core::api::ApprovalInfo) -> Option<&'static str> {
    if review_is_complete(approval) {
        return None;
    }
    Some(match review_availability_label(approval) {
        "complete" | "incomplete" => {
            "review limitation: essential review facts are incomplete; this approval is not fully reviewed."
        }
        _ => {
            "review limitation: review details are unavailable for this device or call; this approval is not fully reviewed."
        }
    })
}

/// Render the Host-supplied review facts without inventing a value.
///
/// Values arrive already bounded and credential-masked; the CLI only escapes
/// terminal control characters. Empty facts stay empty and are omitted.
fn push_review_facts(out: &mut String, approval: &whalerein_core::api::ApprovalInfo, indent: &str) {
    out.push_str(&format!(
        "{indent}review: {}\n",
        review_availability_label(approval)
    ));
    for (label, value) in [
        ("action", &approval.review_action),
        ("target", &approval.review_target),
        ("impact", &approval.review_impact),
    ] {
        if !value.is_empty() {
            out.push_str(&format!("{indent}{label}: {}\n", sanitize_field(value)));
        }
    }
    if let Some(limitation) = review_limitation(approval) {
        out.push_str(&format!("{indent}{limitation}\n"));
    }
}

/// Human detail for one approval read. State and decision use the same wire
/// names as the JSON paths.
pub fn render_approval(approval: &whalerein_core::api::ApprovalInfo) -> String {
    let mut out = format!(
        "approval: {}\nstate: {}\ndecision: {}\nsession: {}\ntool: {}\nversion: {}\ndigest: {}\nreason: {}\nexpires at: {}\n",
        sanitize_field(&approval.approval_id),
        sanitize_field(&approval.state),
        sanitize_field(&approval.decision),
        sanitize_field(&approval.session_id),
        sanitize_field(&approval.tool_name),
        approval.version,
        hex::encode(&approval.digest),
        sanitize_field(&approval.reason),
        relative_time(approval.expires_at_unix_ms)
    );
    if !approval.call_id.is_empty() {
        out.push_str(&format!("call: {}\n", sanitize_field(&approval.call_id)));
    }
    if !approval.instance_id.is_empty() {
        out.push_str(&format!(
            "instance: {}\n",
            sanitize_field(&approval.instance_id)
        ));
    }
    push_review_facts(&mut out, approval, "");
    out
}

pub fn render_approvals(approvals: &[whalerein_core::api::ApprovalInfo], host: &str) -> String {
    if approvals.is_empty() {
        return "No pending approvals.\n".into();
    }
    approvals
        .iter()
        .map(|a| {
            let mut out = format!(
                "{}  {}  {}\n",
                sanitize_field(&a.approval_id),
                sanitize_field(&a.tool_name),
                sanitize_field(&a.reason)
            );
            push_review_facts(&mut out, a, "  ");
            let id = shell_quote(&a.approval_id);
            let host = shell_quote(host);
            out.push_str(&format!(
                "  Approve: whalerein session approval approve {id} --host {host}\n  Reject: whalerein session approval reject {id} --host {host}\n"
            ));
            out
        })
        .collect()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod typed_output_tests;

#[cfg(test)]
mod typed_content_tests;

#[cfg(test)]
mod cli_contract_tests;

#[cfg(test)]
mod block_preview_tests;

#[cfg(test)]
mod history_output_tests;

#[cfg(test)]
mod coverage_tests;

#[cfg(test)]
mod error_action_tests;
