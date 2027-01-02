use super::*;
use crate::router::TARGET_CHANGED_BEFORE_DISPATCH;

/// Bounds for `SendMessage` attachment parts (contract §1.4). The counts and
/// sizes are validated before any bytes are fetched, decrypted or staged.
pub(crate) const MAX_UPLOADED_FILES: usize = 5;
pub(crate) const MAX_UPLOADED_PLAINTEXT_BYTES: u64 = 15 * 1024 * 1024;
pub(crate) const MAX_UPLOADED_CIPHERTEXT_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_INLINE_FILES: usize = 4;
pub(crate) const MAX_INLINE_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_REMOTE_REFS: usize = 20;

/// Longest `SearchWorkspaceFiles.query` the Host accepts. A search query is a
/// display string, not a document: a megabyte query is a client bug.
pub(crate) const MAX_SEARCH_QUERY_BYTES: usize = 512;

/// Associated data binding one uploaded-file ciphertext. Core seals the
/// plaintext with this exact constant; changing one side silently breaks every
/// upload, so both sides must update together.
pub(crate) const UPLOAD_AAD: &[u8] = b"whalerein/upload/v1";

pub(crate) fn model_selection_payload(result: &serde_json::Value) -> Option<ResponsePayload> {
    let selection: crate::ModelSelectionReceipt =
        serde_json::from_value(result.get("model_selection")?.clone()).ok()?;
    Some(ResponsePayload {
        payload: Some(response_payload::Payload::ModelSelectionReceipt(
            whalerein_proto::ModelSelectionReceipt {
                selected: Some(whalerein_proto::ModelChoice {
                    provider: selection.provider,
                    model: selection.model,
                    effort: selection.effort,
                }),
                effect_scope: selection.effect_scope,
                default_persistence: selection.default_persistence,
            },
        )),
        ..Default::default()
    })
}

pub(crate) fn model_choice(choice: crate::ModelChoice) -> whalerein_proto::ModelChoice {
    whalerein_proto::ModelChoice {
        provider: choice.provider,
        model: choice.model,
        effort: choice.effort,
    }
}

pub(crate) fn model_catalog(catalog: crate::ModelCatalog) -> whalerein_proto::ModelCatalog {
    let complete = catalog.failures.is_empty();
    whalerein_proto::ModelCatalog {
        default_selection: catalog.default_selection.map(model_choice),
        groups: catalog
            .groups
            .into_iter()
            .map(|group| whalerein_proto::ModelProvider {
                id: group.id,
                name: group.name,
                models: group
                    .models
                    .into_iter()
                    .map(|model| whalerein_proto::ModelEntry {
                        id: model.id,
                        name: model.label,
                        efforts: model
                            .efforts
                            .into_iter()
                            .map(|effort| whalerein_proto::ModelEffort {
                                name: effort.clone(),
                                id: effort,
                            })
                            .collect(),
                        default_effort: model.default_effort.unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect(),
        failures: catalog
            .failures
            .into_iter()
            .map(|failure| whalerein_proto::ModelProviderFailure {
                id: failure.id,
                name: failure.name,
                code: ErrorCode::Unavailable as i32,
            })
            .collect(),
        effect_scope: catalog.effect_scope.unwrap_or_else(|| "source".into()),
        complete,
    }
}

/// Opaque pagination cursor: the filter scope, the inventory snapshot digest
/// and the last emitted session. The scope digest rejects a cursor produced
/// under different filters; the snapshot digest rejects a page whose ordered
/// inventory changed, instead of silently starting from a shifted position.
pub(crate) fn encode_session_cursor(scope: &str, snapshot: &str, last_session: &str) -> String {
    format!("v2.{scope}.{snapshot}.{last_session}")
}

pub(crate) fn decode_session_cursor(cursor: &str) -> Option<(String, String, String)> {
    let rest = cursor.strip_prefix("v2.")?;
    let mut parts = rest.split('.');
    let scope = parts.next()?;
    let snapshot = parts.next()?;
    let last = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let hex64 =
        |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !hex64(scope) || !hex64(snapshot) || last.is_empty() {
        return None;
    }
    Some((scope.to_string(), snapshot.to_string(), last.to_string()))
}

/// Stable digest of the complete filter scope for one session page.
pub(crate) fn session_filter_scope(
    instance_id: Option<&str>,
    query: &str,
    cwd: Option<&str>,
    include_archived: bool,
) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"whalerein/hub/session-scope/v2");
    hasher.update([0u8]);
    hasher.update(instance_id.unwrap_or("*").as_bytes());
    hasher.update([0u8]);
    // The Hub evaluates the query case-insensitively and treats any run of
    // whitespace as one separator, so equivalent spellings share one scope.
    let normalized_query = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    hasher.update(normalized_query.as_bytes());
    hasher.update([0u8]);
    hasher.update(cwd.unwrap_or("").as_bytes());
    hasher.update([0u8, include_archived as u8]);
    hex::encode(hasher.finalize())
}

/// Stable digest of the ordered page inventory: instance id plus session id.
pub(crate) fn session_page_digest(sessions: &[(&str, &str)]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"whalerein/hub/session-page/v2");
    for (instance, session) in sessions {
        hasher.update([0u8]);
        hasher.update(instance.as_bytes());
        hasher.update([0u8]);
        hasher.update(session.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// One visible session tagged with the Agent that owns it for one list page.
pub(crate) struct SessionListEntry {
    pub instance_id: String,
    pub operations: Vec<String>,
    pub agent_available: bool,
    pub session: crate::VisibleSession,
}

impl SessionListEntry {
    /// Every whitespace-separated query term must appear in the title or cwd;
    /// cwd is exact. The caller lowercases the needle once.
    pub(crate) fn matches(&self, needle: &str, cwd: Option<&str>) -> bool {
        if let Some(cwd) = cwd {
            if self.session.cwd.as_deref() != Some(cwd) {
                return false;
            }
        }
        let terms: Vec<&str> = needle.split_whitespace().collect();
        if terms.is_empty() {
            return true;
        }
        let title = self.session.title.to_lowercase();
        let cwd = self.session.cwd.as_deref().unwrap_or("").to_lowercase();
        terms
            .iter()
            .all(|term| title.contains(term) || cwd.contains(term))
    }

    /// A session is active when it needs confirmation or is running.
    pub(crate) fn active(&self) -> bool {
        self.session.needs_confirmation || self.session.running
    }
}

/// Last path component of a workspace path, accepting both separators.
pub(crate) fn workspace_name(cwd: &str) -> String {
    let trimmed = cwd.trim().trim_end_matches(['/', '\\']);
    let component = trimmed
        .rsplit(['/', '\\'])
        .find(|component| !component.is_empty());
    match component {
        Some(component) => component.to_string(),
        None => cwd.trim().to_string(),
    }
}

/// Project per-workspace summaries over the query/cwd-filtered inventory.
///
/// The same `cwd` on two Agents is two Workspaces because it is two distinct
/// project roots with independent session counts. Empty `cwd` rows are not
/// workspaces.
pub(crate) fn workspace_summaries(
    entries: &[SessionListEntry],
) -> Vec<whalerein_proto::WorkspaceSummary> {
    use std::collections::BTreeMap;

    struct Accumulator {
        session_count: u32,
        active_count: u32,
        latest: i64,
    }

    let mut grouped: BTreeMap<(String, String), Accumulator> = BTreeMap::new();
    for entry in entries {
        let Some(cwd) = entry
            .session
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.trim().is_empty())
        else {
            continue;
        };
        let accumulator = grouped
            .entry((entry.instance_id.clone(), cwd.to_string()))
            .or_insert(Accumulator {
                session_count: 0,
                active_count: 0,
                latest: i64::MIN,
            });
        accumulator.session_count += 1;
        if entry.active() {
            accumulator.active_count += 1;
        }
        accumulator.latest = accumulator.latest.max(entry.session.updated_at_unix_ms);
    }
    let mut summaries: Vec<whalerein_proto::WorkspaceSummary> = grouped
        .into_iter()
        .map(
            |((instance_id, cwd), accumulator)| whalerein_proto::WorkspaceSummary {
                name: workspace_name(&cwd),
                cwd,
                instance_id,
                session_count: accumulator.session_count,
                active_count: accumulator.active_count,
                latest_updated_at_unix_ms: accumulator.latest,
            },
        )
        .collect();
    summaries.sort_by(|left, right| {
        right
            .latest_updated_at_unix_ms
            .cmp(&left.latest_updated_at_unix_ms)
            .then_with(|| left.instance_id.cmp(&right.instance_id))
            .then_with(|| left.cwd.cmp(&right.cwd))
    });
    summaries
}

pub(crate) fn proto_session(
    instance_id: &str,
    operations: &[String],
    agent_available: bool,
    session: crate::VisibleSession,
) -> whalerein_proto::SessionSummary {
    let origin = if session.parent_session_id.is_some() {
        "fork"
    } else {
        ""
    };
    whalerein_proto::SessionSummary {
        session_id: session.session_id.as_str().to_string(),
        title: session.title,
        cwd: session.cwd.unwrap_or_default(),
        parent_session_id: session.parent_session_id.unwrap_or_default(),
        origin: origin.into(),
        created_at_unix_ms: 0,
        updated_at_unix_ms: session.updated_at_unix_ms,
        running: session.running,
        agent_available,
        queued_prompts: session.queued_prompts,
        instance_id: instance_id.to_string(),
        source_capabilities: Some(source_capabilities(operations)),
        needs_confirmation: session.needs_confirmation,
        archived: session.archived,
        ..Default::default()
    }
}

/// Per-response projection seams for Host attachment occurrences.
///
/// Both fields describe the same response scope: `seal` issues the short-lived
/// capability handle a read needs, and `cache_key` derives the stable content
/// key a client uses for its local copy. Keeping them together means a
/// projection can never publish one without the other.
pub(crate) struct AttachmentProjection<'a> {
    pub(crate) seal: &'a dyn Fn(&crate::NativeAttachmentRef) -> String,
    pub(crate) cache_key: &'a dyn Fn(&crate::NativeAttachmentRef) -> String,
}

/// Project one attachment occurrence with its capability handle and cache key.
pub(crate) fn attachment_content(
    attachment: crate::AttachmentContent,
    projection: &AttachmentProjection<'_>,
) -> whalerein_proto::AttachmentContent {
    let metadata = attachment.native.as_ref().map(|native| {
        (
            (projection.seal)(native),
            (projection.cache_key)(native),
            native.width.unwrap_or_default(),
            native.height.unwrap_or_default(),
        )
    });
    let (attachment_ref, cache_key, width, height) = metadata.unwrap_or_default();
    whalerein_proto::AttachmentContent {
        media_type: attachment.media_type,
        name: attachment.name,
        size: attachment.size,
        available: attachment.available,
        attachment_ref,
        cache_key,
        width,
        height,
    }
}

pub(crate) fn history_change(
    message: crate::HistoryMessage,
    projection: &AttachmentProjection<'_>,
) -> whalerein_proto::MessageUpsert {
    // RFC v1 delivery identity is projected only for user messages (Core
    // reconciles optimistic/carried sends from `ConversationMessage.delivery_id`
    // and ignores it on other roles).
    let delivery_id = if message.role == "user" {
        message.delivery_id.unwrap_or_default()
    } else {
        String::new()
    };
    whalerein_proto::MessageUpsert {
        message: Some(whalerein_proto::ConversationMessage {
            message_id: message.message_id,
            role: role_code(&message.role),
            blocks: history_blocks(message.text, message.blocks, projection),
            authored_at_unix_ms: message.authored_at_unix_ms,
            delivery_id,
        }),
        origin: None,
    }
}

pub(crate) fn history_blocks(
    text: String,
    mut blocks: Vec<crate::HistoryBlock>,
    projection: &AttachmentProjection<'_>,
) -> Vec<whalerein_proto::ContentBlock> {
    use whalerein_proto::content_block::Content;
    if blocks.is_empty() {
        blocks.push(crate::HistoryBlock::Text { text });
    }
    blocks
        .into_iter()
        .enumerate()
        .map(|(index, block)| whalerein_proto::ContentBlock {
            // A settled message uses the same block identity as its native
            // attempt, so clients can reconcile the exact preview prefix.
            block_id: match &block {
                crate::HistoryBlock::Text { .. } => format!("text-{index}"),
                crate::HistoryBlock::Reasoning { .. } => format!("reasoning-{index}"),
                crate::HistoryBlock::ToolActivity(activity) => activity.call_id.clone(),
                crate::HistoryBlock::Notice(_) => "notice".into(),
                // Attachment blocks are positional: two images in one message
                // must not share an identity, or a shell that keys rows by
                // block id collapses or reorders them.
                crate::HistoryBlock::Attachment(_) => format!("attachment-{index}"),
            },
            content: Some(match block {
                crate::HistoryBlock::Text { text } => {
                    Content::Text(whalerein_proto::TextContent { text })
                }
                crate::HistoryBlock::Reasoning { text } => {
                    Content::Reasoning(whalerein_proto::ReasoningContent { text })
                }
                crate::HistoryBlock::ToolActivity(activity) => {
                    Content::ToolActivity(whalerein_proto::ToolActivity {
                        call_id: activity.call_id,
                        stages: activity
                            .stages
                            .into_iter()
                            .map(|stage| stage as i32)
                            .collect(),
                        name: activity.name,
                        summary: activity.summary,
                        result: activity
                            .result
                            .into_iter()
                            .map(|part| whalerein_proto::ToolResultPart {
                                content: Some(match part {
                                    crate::ToolResultPart::Text { text } => {
                                        whalerein_proto::tool_result_part::Content::Text(
                                            whalerein_proto::TextContent { text },
                                        )
                                    }
                                    crate::ToolResultPart::Attachment(attachment) => {
                                        whalerein_proto::tool_result_part::Content::Attachment(
                                            attachment_content(attachment, projection),
                                        )
                                    }
                                }),
                            })
                            .collect(),
                        outcome: activity.outcome as i32,
                        progress: activity.progress,
                        failure_code: activity.failure_code,
                        questions: activity
                            .questions
                            .into_iter()
                            .map(|item| whalerein_proto::QuestionItem {
                                id: item.id,
                                question: item.question,
                                detail: None,
                                header: item.header,
                                options: item
                                    .options
                                    .into_iter()
                                    .map(|label| whalerein_proto::QuestionOption {
                                        label,
                                        description: None,
                                    })
                                    .collect(),
                                multi_select: item.multi_select,
                                intent: None,
                            })
                            .collect(),
                    })
                }
                crate::HistoryBlock::Notice(notice) => {
                    Content::Notice(whalerein_proto::NoticeContent {
                        category: notice.category as i32,
                        state: notice.state as i32,
                        summary: notice.summary,
                    })
                }
                crate::HistoryBlock::Attachment(attachment) => {
                    Content::Attachment(attachment_content(attachment, projection))
                }
            }),
        })
        .collect()
}

/// Trim one history page to the caller's byte budget.
///
/// The Hub applies this fallback to an adapter page that is still over budget.
/// The cut starts at the oldest content, never at the newest answer: a message
/// is compacted only when that actually shrinks the page. The trim set is
/// chosen globally rather than greedily per row: rows that individually save
/// at least the floor are preferred, redundant older rows are restored
/// whenever later rows still cover the overage (so a small older prompt stays
/// intact while a newer heavy row absorbs the cut), and rows below the floor
/// are trimmed only as a collective last resort when no floor-sized set can
/// fit. Within the chosen set, rows are relaxed newest-first to the least
/// aggressive variant that still meets the target, so the newest content keeps
/// as much as possible. Rows keep their message ids and are never dropped (only
/// their blocks change), so the page's cursors and continuation token stay
/// valid; a trimmed row always ends with the explicit truncation marker and is
/// never blank. Returns true only when the batch cannot be made to fit even as
/// marked rows; the caller then reports the page as too large instead of
/// silently dropping a committed message.
pub(crate) fn fit_history_page(page: &mut whalerein_proto::HistoryPage, max_bytes: usize) -> bool {
    let Some(batch) = page.batch.as_mut() else {
        return false;
    };
    if max_bytes == 0 || batch.encoded_len() <= max_bytes {
        return false;
    }
    let marker = || whalerein_proto::ContentBlock {
        block_id: "truncated".into(),
        content: Some(whalerein_proto::content_block::Content::Text(
            whalerein_proto::TextContent {
                text: "Content truncated to the history page budget".into(),
            },
        )),
    };
    let original_total = batch.encoded_len();
    let target = original_total - max_bytes;
    // Do not sacrifice a row when compacting it saves only a handful of bytes:
    // a small prompt is cheaper intact than as a marker, and a newer heavy row
    // will absorb the cut. The floor still lets very small budgets trim rows
    // that genuinely shed bytes. Rows below the floor are considered only by
    // the collective fallback below.
    let minimum_saving = (max_bytes / 32).clamp(2, 1024);
    let rows = history_trim_candidates(batch, &marker, original_total);
    // Pass 1: only rows whose trim meaningfully shrinks the page (at or above
    // the floor) may absorb the cut. Within that set, redundant older rows are
    // restored whenever later rows still cover the overage.
    if let Some(chosen) =
        choose_history_trim_variants(&rows, target, |row| row.max_saving() >= minimum_saving)
    {
        apply_history_trim_variants(batch, &rows, &chosen);
        return false;
    }
    // Pass 2: rows below the floor may be trimmed when only their combined
    // reduction fits the page. The same oldest-first selection/restoration
    // applies, so sub-floor rows are used only as far as the target needs.
    if let Some(chosen) = choose_history_trim_variants(&rows, target, |_| true) {
        apply_history_trim_variants(batch, &rows, &chosen);
        return false;
    }
    // Even the most aggressive trims cannot fit. Commit marker-only variants
    // for every row that shrinks so the caller still fails closed on size; the
    // marker itself must fit, otherwise the client cannot tell the retained
    // content was bounded. Rows are never dropped or left with zero blocks.
    let minimal: Vec<(usize, usize)> = rows
        .iter()
        .enumerate()
        .map(|(row_index, row)| (row_index, row.variants.len() - 1))
        .collect();
    apply_history_trim_variants(batch, &rows, &minimal);
    batch.encoded_len() > max_bytes
}

struct HistoryTrimVariant {
    blocks: Vec<whalerein_proto::ContentBlock>,
    /// Bytes this variant removes from the whole batch compared with the
    /// original row (additive across rows because every change is an
    /// independent length-delimited element).
    saving: usize,
}

struct HistoryTrimRow {
    change_index: usize,
    /// Candidate variants ordered from least aggressive (keeps the most
    /// original blocks) to most aggressive (marker only), with strictly
    /// increasing savings.
    variants: Vec<HistoryTrimVariant>,
}

impl HistoryTrimRow {
    fn max_saving(&self) -> usize {
        self.variants.last().map_or(0, |variant| variant.saving)
    }
}

/// Measure every shrinking trim variant of every trimmable row, restoring the
/// batch to its original blocks before returning.
fn history_trim_candidates(
    batch: &mut whalerein_proto::HistoryBatch,
    marker: &impl Fn() -> whalerein_proto::ContentBlock,
    original_total: usize,
) -> Vec<HistoryTrimRow> {
    let mut rows = Vec::new();
    for change_index in 0..batch.changes.len() {
        let Some(message) = batch.changes[change_index].message.as_ref() else {
            continue;
        };
        if message.blocks.is_empty() {
            continue;
        }
        let original_blocks = message.blocks.clone();
        let block_count = original_blocks.len();
        let mut variants = Vec::new();
        // Try the least aggressive trim first: keep the newest original blocks
        // and replace the trimmed tail with the marker; the last candidate
        // replaces the whole block list with the marker alone. Only variants
        // that actually shrink the page are useful.
        for kept in (0..block_count).rev() {
            let mut blocks = original_blocks[..kept].to_vec();
            blocks.push(marker());
            batch.changes[change_index]
                .message
                .as_mut()
                .expect("message checked above")
                .blocks = blocks.clone();
            let total = batch.encoded_len();
            if total < original_total {
                variants.push(HistoryTrimVariant {
                    blocks,
                    saving: original_total - total,
                });
            }
        }
        batch.changes[change_index]
            .message
            .as_mut()
            .expect("message checked above")
            .blocks = original_blocks;
        if !variants.is_empty() {
            rows.push(HistoryTrimRow {
                change_index,
                variants,
            });
        }
    }
    rows
}

/// Choose the rows to trim and one variant per row so their combined saving
/// covers `target`, considering only rows accepted by `allow_row`.
///
/// The newest selected row is the earliest row whose prefix of eligible rows
/// can cover the target, so no newer row is ever touched unnecessarily. Older
/// redundant rows are then removed newest-first, which leaves the cut on the
/// oldest rows that are actually needed and restores small older rows whenever
/// later rows can absorb the overage. Finally variants are relaxed
/// newest-first to the least aggressive choice that still covers the target.
fn choose_history_trim_variants(
    rows: &[HistoryTrimRow],
    target: usize,
    allow_row: impl Fn(&HistoryTrimRow) -> bool,
) -> Option<Vec<(usize, usize)>> {
    let mut cumulative = 0usize;
    let mut prefix_end = None;
    for (row_index, row) in rows.iter().enumerate() {
        if !allow_row(row) {
            continue;
        }
        cumulative = cumulative.saturating_add(row.max_saving());
        if cumulative >= target {
            prefix_end = Some(row_index);
            break;
        }
    }
    let end = prefix_end?;
    let mut selected: Vec<usize> = (0..=end)
        .filter(|&row_index| allow_row(&rows[row_index]))
        .collect();
    let mut total: usize = selected
        .iter()
        .map(|&row_index| rows[row_index].max_saving())
        .sum();
    // Drop redundant rows newest-first: the last selected row is required by
    // construction, and older rows survive only when later rows cannot cover
    // the target without them.
    for position in (0..selected.len()).rev() {
        let row_index = selected[position];
        let saving = rows[row_index].max_saving();
        if total.saturating_sub(saving) >= target {
            total -= saving;
            selected.remove(position);
        }
    }
    let mut chosen: Vec<(usize, usize)> = selected
        .iter()
        .map(|&row_index| (row_index, rows[row_index].variants.len() - 1))
        .collect();
    let mut savings = total;
    // Relax newest rows first to the least aggressive variant that still keeps
    // the aggregate reduction at or above the target. Older rows keep the
    // deeper cut so newer content stays as complete as possible.
    for position in (0..chosen.len()).rev() {
        let (row_index, current_variant) = chosen[position];
        let current_saving = rows[row_index].variants[current_variant].saving;
        let mut best_variant = current_variant;
        for (candidate, variant) in rows[row_index]
            .variants
            .iter()
            .enumerate()
            .take(current_variant)
        {
            if savings - current_saving + variant.saving >= target {
                best_variant = candidate;
                break;
            }
        }
        savings = savings - current_saving + rows[row_index].variants[best_variant].saving;
        chosen[position] = (row_index, best_variant);
    }
    Some(chosen)
}

fn apply_history_trim_variants(
    batch: &mut whalerein_proto::HistoryBatch,
    rows: &[HistoryTrimRow],
    chosen: &[(usize, usize)],
) {
    for &(row_index, variant_index) in chosen {
        let row = &rows[row_index];
        let blocks = row.variants[variant_index].blocks.clone();
        batch.changes[row.change_index]
            .message
            .as_mut()
            .expect("trimmable row has a message")
            .blocks = blocks;
    }
}

pub(crate) fn event_batch(
    from: Option<&crate::HistoryCursor>,
    messages: Vec<crate::HistoryMessage>,
    to: &crate::HistoryCursor,
    live_epoch: &str,
    projection: &AttachmentProjection<'_>,
) -> whalerein_proto::HistoryBatch {
    let changes = messages
        .into_iter()
        .map(|mut message| {
            let origin =
                message
                    .origin_attempt
                    .take()
                    .map(|attempt_id| whalerein_proto::AttemptRef {
                        live_epoch: live_epoch.into(),
                        attempt_id,
                    });
            let mut change = history_change(message, projection);
            change.origin = origin;
            change
        })
        .collect();
    whalerein_proto::HistoryBatch {
        from_cursor: from
            .map(|cursor| cursor.0.clone())
            .unwrap_or_else(|| "history-start".into()),
        to_cursor: to.0.clone(),
        batch_id: hex::encode(crate::util::random_bytes(16)),
        changes,
        projection_id: WATCH_PROJECTION.into(),
    }
}

pub(crate) struct WatchContext {
    #[cfg(feature = "test-support")]
    pub(crate) fixture_watch_drops: Arc<watch::FixtureWatchDrops>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) device: DeviceId,
    pub(crate) registry: Arc<ChannelRegistry>,
    pub(crate) outbox: Outbox,
    pub(crate) channel: Arc<SecureChannel>,
    pub(crate) host_id: String,
    pub(crate) device_id: String,
    pub(crate) watch_id: String,
    pub(crate) session: whalerein_proto::SessionKey,
    pub(crate) public_session: PublicSessionId,
    pub(crate) identity: HostIdentity,
    pub(crate) authority: String,
    pub(crate) instance: String,
    /// Staged session authorities shared with the router so a withdrawn
    /// session cannot retain its permit until expiry.
    pub(crate) session_authorities: Arc<Mutex<HashMap<String, whalerein_proto::ScopedAuthority>>>,
}

pub(crate) fn live_frame_parts(
    update: crate::LiveUpdate,
) -> (String, whalerein_proto::live_frame::Payload) {
    use whalerein_proto::{
        live_frame::Payload, AttemptEnded, AttemptOutcome, AttemptStarted, BlockKind,
        LiveBlockDelta, LiveBlockReset,
    };
    match update {
        crate::LiveUpdate::Started { .. } => (String::new(), Payload::Started(AttemptStarted {})),
        crate::LiveUpdate::Delta {
            block_id,
            kind,
            text,
        } => {
            let kind = match kind {
                crate::LiveBlockKind::Text => BlockKind::Text,
                crate::LiveBlockKind::Reasoning => BlockKind::Reasoning,
            };
            (
                block_id,
                Payload::Delta(LiveBlockDelta {
                    kind: kind as i32,
                    text,
                }),
            )
        }
        crate::LiveUpdate::Reset {
            block_id,
            kind,
            text,
        } => {
            let kind = match kind {
                crate::LiveBlockKind::Text => BlockKind::Text,
                crate::LiveBlockKind::Reasoning => BlockKind::Reasoning,
            };
            (
                block_id,
                Payload::Reset(LiveBlockReset {
                    kind: kind as i32,
                    text,
                }),
            )
        }
        crate::LiveUpdate::Ended { committed, .. } => (
            String::new(),
            Payload::Ended(AttemptEnded {
                outcome: if committed {
                    AttemptOutcome::Committed as i32
                } else {
                    AttemptOutcome::Abandoned as i32
                },
            }),
        ),
    }
}

pub(crate) fn request_is_expired(expires_at_unix_ms: i64, now_unix_ms: i64) -> bool {
    expires_at_unix_ms != 0 && expires_at_unix_ms <= now_unix_ms
}

/// True when one signed permit is bound to this exact Host process scope.
///
/// `route` is the locally trusted Cloud route: a permit for another workspace,
/// service origin, environment, serving node or route generation is not
/// installed even when its signature is valid.
pub(crate) fn authority_scope_matches(
    host_id: &str,
    authority: &whalerein_proto::ScopedAuthority,
    route: &CloudRoute,
    device_id: &str,
    session_id: &str,
) -> bool {
    const AUTH_VERSION: &str = "whalerein/v1/scoped-authority-v2";
    !route.workspace_id.is_empty()
        && !route.issuer.is_empty()
        && !route.audience.is_empty()
        && authority.auth_version == AUTH_VERSION
        && authority.host_id == host_id
        && authority.device_id == device_id
        && authority.session_id == session_id
        && !authority.session_id.is_empty()
        && authority.workspace_id == route.workspace_id
        && authority.issuer == route.issuer
        && authority.audience == route.audience
        && authority.environment == route.environment
        && authority.session_proof_public_key.len() == 32
}

pub(crate) fn authority_canonical(authority: &whalerein_proto::ScopedAuthority) -> String {
    format!(
        "whalerein/v1/scoped-authority-v2\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}",
        authority.authority_id,
        authority.issuer,
        authority.audience,
        authority.environment,
        authority.workspace_id,
        authority.host_id,
        authority.device_id,
        authority.session_id,
        base64_url_no_pad(&authority.session_proof_public_key),
        authority.policy_revision,
        authority.issued_at_unix_ms,
        authority.expires_at_unix_ms,
        authority.key_id,
    )
}

pub(crate) fn base64_url_no_pad(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Canonical signed text of one App-session proof.
///
/// A managed Device signs possession of its App-session proof key over this
/// exact string, bind it to the finished SIGMA-I transcript and carry it in the
/// encrypted, Device-signed Msg 3 (`ChannelFinish.session_proof`). The Host must
/// reproduce the bytes Core and Access produce, so this builder is kept
/// byte-identical to `crates/core/src/access/http.rs` (`session_proof_input`) and
/// `services/access/internal/external/host_clients.go` (`sessionProofInput`):
///
/// `whalerein/v1/session-proof|{session}|{host}|{device}|{channel}|{b64url(hash)}|{issued}|{expires}`
///
/// `transcript_hash` is base64url-encoded without padding. A drift in this
/// format fails closed at Msg 3; the hub golden-vector test pins it.
pub(crate) fn session_proof_canonical(
    session_id: &str,
    host_id: &str,
    device_id: &str,
    channel_id: &str,
    transcript_hash: &[u8; 32],
    issued_at_unix_ms: i64,
    expires_at_unix_ms: i64,
) -> String {
    format!(
        "whalerein/v1/session-proof|{}|{}|{}|{}|{}|{}|{}",
        session_id,
        host_id,
        device_id,
        channel_id,
        base64_url_no_pad(transcript_hash),
        issued_at_unix_ms,
        expires_at_unix_ms
    )
}

pub(crate) const LIVE_DELTA_COALESCE_WINDOW: std::time::Duration =
    std::time::Duration::from_millis(40);
pub(crate) const LIVE_DELTA_MAX_BYTES: usize = 4096;
/// Headroom reserved for the AEAD tag/nonce, the `EventEnvelope` fields, the
/// outer `WsFrame` header and its channel name. An encoded `EventPayload` at
/// or below `MAX_FRAME - EVENT_FRAME_HEADROOM` always encodes into one frame.
const EVENT_FRAME_HEADROOM: usize = 16 * 1024;
/// Largest encoded `EventPayload` the watch task seals and hands to the
/// writer. A larger event would make `Frame::encode` fail, recycling the relay
/// connection and dropping every device watch, so it is replaced by a Reset.
pub(crate) const MAX_EVENT_PAYLOAD_BYTES: usize =
    crate::transport::ws::MAX_FRAME - EVENT_FRAME_HEADROOM;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CoalescedLiveDelta {
    pub(crate) attempt: String,
    pub(crate) block_id: String,
    pub(crate) kind: crate::LiveBlockKind,
    pub(crate) first_seq: u64,
    pub(crate) last_seq: u64,
    pub(crate) text: String,
}

#[derive(Default)]
pub(crate) struct LiveDeltaCoalescer {
    pending: Option<CoalescedLiveDelta>,
    last_emit_at: Option<tokio::time::Instant>,
}

impl LiveDeltaCoalescer {
    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.pending.as_ref()?;
        Some(
            self.last_emit_at
                .map(|last| last + LIVE_DELTA_COALESCE_WINDOW)
                .unwrap_or_else(tokio::time::Instant::now),
        )
    }

    pub(crate) fn push(
        &mut self,
        now: tokio::time::Instant,
        attempt: String,
        block_id: String,
        kind: crate::LiveBlockKind,
        seq: u64,
        text: String,
    ) -> Vec<CoalescedLiveDelta> {
        let mut out = Vec::new();
        let same_key = self
            .pending
            .as_ref()
            .is_some_and(|p| p.attempt == attempt && p.block_id == block_id && p.kind == kind);
        if !same_key {
            if let Some(prev) = self.pending.take() {
                self.last_emit_at = Some(now);
                out.push(prev);
            }
        }
        if let Some(pending) = self.pending.as_mut() {
            pending.text.push_str(&text);
            pending.last_seq = seq;
            if pending.text.len() >= LIVE_DELTA_MAX_BYTES {
                if let Some(flushed) = self.pending.take() {
                    self.last_emit_at = Some(now);
                    out.push(flushed);
                }
            }
            return out;
        }
        let within_window = self
            .last_emit_at
            .is_some_and(|last| now.saturating_duration_since(last) < LIVE_DELTA_COALESCE_WINDOW);
        if !within_window || text.len() >= LIVE_DELTA_MAX_BYTES {
            self.last_emit_at = Some(now);
            out.push(CoalescedLiveDelta {
                attempt,
                block_id,
                kind,
                first_seq: seq,
                last_seq: seq,
                text,
            });
        } else {
            self.pending = Some(CoalescedLiveDelta {
                attempt,
                block_id,
                kind,
                first_seq: seq,
                last_seq: seq,
                text,
            });
        }
        out
    }

    pub(crate) fn flush(&mut self, now: tokio::time::Instant) -> Option<CoalescedLiveDelta> {
        let flushed = self.pending.take()?;
        self.last_emit_at = Some(now);
        Some(flushed)
    }
}

pub(crate) async fn run_watch(
    mut events: mpsc::Receiver<crate::RoutedEvent>,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    context: WatchContext,
) {
    let WatchContext {
        #[cfg(feature = "test-support")]
        fixture_watch_drops,
        hub,
        device,
        registry,
        outbox,
        channel,
        host_id,
        device_id,
        watch_id,
        session,
        public_session,
        identity,
        authority,
        instance,
        session_authorities,
    } = context;
    let live_epoch = format!("watch:{watch_id}");
    let mut live_seq = 0u64;
    let mut coalescer = LiveDeltaCoalescer::default();
    let emit = |payload: whalerein_proto::EventPayload, live: bool| {
        // Defensive frame guard: an event above the transport budget would
        // make the writer's `Frame::encode` fail and recycle the whole relay
        // connection, dropping every active device watch. Replace only such
        // oversized events with a small Reset so the client resynchronizes
        // through bounded history reads; valid events below the bound are
        // emitted unchanged.
        let oversized = payload.encoded_len() > MAX_EVENT_PAYLOAD_BYTES;
        let live = live && !oversized;
        let payload = if oversized {
            whalerein_proto::EventPayload {
                update: Some(whalerein_proto::SessionUpdate {
                    watch_id: watch_id.clone(),
                    session: Some(session.clone()),
                    payload: Some(whalerein_proto::session_update::Payload::Reset(
                        whalerein_proto::HistoryReset {
                            reason: "source event exceeds the transport budget".into(),
                        },
                    )),
                }),
                watch_closed: None,
                catalog_changed: None,
            }
        } else {
            payload
        };
        let created_at = crate::util::now_unix_ms();
        let aad = crate::transport::crypto::EventAad {
            host_id: &host_id,
            device_id: &device_id,
            channel_id: channel.channel_id(),
            created_at_unix_ms: created_at,
        };
        let Ok(frame) = channel.seal_event(
            &crate::transport::crypto::event_aad(&aad),
            &payload.encode_to_vec(),
        ) else {
            return false;
        };
        let envelope = whalerein_proto::EventEnvelope {
            host_id: host_id.clone(),
            device_id: device_id.clone(),
            channel_id: channel.channel_id().to_string(),
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            created_at_unix_ms: created_at,
            trace_id: String::new(),
            relay_version: relay_version(),
            payload_reference: None,
            catalog_changed: false,
        };
        let is_live_lifecycle = live
            && matches!(
                payload.update.as_ref().and_then(|u| u.payload.as_ref()),
                Some(whalerein_proto::session_update::Payload::Live(
                    whalerein_proto::LiveFrame {
                        payload: Some(
                            whalerein_proto::live_frame::Payload::Started(_)
                                | whalerein_proto::live_frame::Payload::Ended(_)
                        ),
                        ..
                    }
                ))
            );
        let outbound = if live {
            Outbound::Live {
                device_id: device_id.clone(),
                envelope,
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                preview: outbox
                    .preview_trace
                    .as_ref()
                    .and_then(|trace| trace.capture.preview(&payload)),
            }
        } else {
            Outbound::Event {
                device_id: device_id.clone(),
                envelope,
            }
        };
        let send_result = if is_live_lifecycle {
            outbox.send_live_lifecycle(outbound)
        } else {
            outbox.send(outbound)
        };
        match send_result {
            Ok(true) => {
                registry.note_watch_delivery(&watch_id, created_at);
                true
            }
            Ok(false) => true,
            Err(()) => false,
        }
    };
    let emit_coalesced = |delta: CoalescedLiveDelta| {
        let attempt = whalerein_proto::AttemptRef {
            live_epoch: live_epoch.clone(),
            attempt_id: delta.attempt,
        };
        let (block_id, payload) = live_frame_parts(crate::LiveUpdate::Delta {
            block_id: delta.block_id,
            kind: delta.kind,
            text: delta.text,
        });
        let update = whalerein_proto::SessionUpdate {
            watch_id: watch_id.clone(),
            session: Some(session.clone()),
            payload: Some(whalerein_proto::session_update::Payload::Live(
                whalerein_proto::LiveFrame {
                    attempt: Some(attempt),
                    block_id,
                    first_seq: delta.first_seq,
                    last_seq: delta.last_seq,
                    payload: Some(payload),
                },
            )),
        };
        emit(
            whalerein_proto::EventPayload {
                update: Some(update),
                watch_closed: None,
                catalog_changed: None,
            },
            true,
        )
    };
    loop {
        tokio::select! {
            _ = &mut cancel => return,
            _ = async {
                match coalescer.deadline() {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(delta) = coalescer.flush(tokio::time::Instant::now()) {
                    if !emit_coalesced(delta) {
                        return;
                    }
                }
            }
            event = events.recv() => {
                let is_live_delta = matches!(
                    event,
                    Some(crate::RoutedEvent::Live {
                        update: crate::LiveUpdate::Delta { .. },
                        ..
                    })
                );
                if !is_live_delta {
                    if let Some(delta) = coalescer.flush(tokio::time::Instant::now()) {
                        if !emit_coalesced(delta) {
                            return;
                        }
                    }
                }
                match event {
                    Some(crate::RoutedEvent::HistoryBatch { from, messages, cursor, .. }) => {
                        #[cfg(feature = "test-support")]
                        if messages.iter().any(|message| message.role == "assistant")
                            && fixture_watch_drops.history.consume(&session.session_id) {
                            // Model loss after publishing this cursor. The client
                            // lease must still expose the new head for repair.
                            registry.note_watch_history(&watch_id, cursor.0);
                            continue;
                        }
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::History(
                                event_batch(
                                    from.as_ref(),
                                    messages,
                                    &cursor,
                                    &live_epoch,
                                    &AttachmentProjection {
                                        seal: &|native| {
                                            crate::transport::attachment_handle::seal(
                                                &identity,
                                                &crate::transport::attachment_handle::AttachmentScope {
                                                    host_id: host_id.clone(),
                                                    authority: authority.clone(),
                                                    instance: instance.clone(),
                                                    session: session.session_id.clone(),
                                                    device: device_id.clone(),
                                                },
                                                native,
                                                crate::util::now_unix_ms() + attachment_ttl_ms(),
                                            )
                                        },
                                        cache_key: &|native| {
                                            crate::transport::attachment_cache::cache_key(
                                                &session.session_id,
                                                native,
                                            )
                                        },
                                    },
                                ),
                            )),
                        };
                        if !emit(whalerein_proto::EventPayload {
                            update: Some(update),
                            watch_closed: None,
                            catalog_changed: None,
                        }, false) {
                            return;
                        }
                        registry.note_watch_history(&watch_id, cursor.0);
                    }
                    Some(crate::RoutedEvent::Live { attempt, update, .. }) => {
                        live_seq += 1;
                        #[cfg(feature = "test-support")]
                        if matches!(&update, crate::LiveUpdate::Delta { .. })
                            && fixture_watch_drops.delta.consume(&session.session_id)
                        {
                            continue;
                        }
                        if let crate::LiveUpdate::Delta {
                            block_id,
                            kind,
                            text,
                        } = update
                        {
                            for delta in coalescer.push(
                                tokio::time::Instant::now(),
                                attempt,
                                block_id,
                                kind,
                                live_seq,
                                text,
                            ) {
                                if !emit_coalesced(delta) {
                                    return;
                                }
                            }
                            continue;
                        }
                        let attempt = whalerein_proto::AttemptRef {
                            live_epoch: live_epoch.clone(),
                            attempt_id: attempt,
                        };
                        let (block_id, payload) = live_frame_parts(update);
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::Live(
                                whalerein_proto::LiveFrame {
                                    attempt: Some(attempt),
                                    block_id,
                                    first_seq: live_seq,
                                    last_seq: live_seq,
                                    payload: Some(payload),
                                },
                            )),
                        };
                        if !emit(
                            whalerein_proto::EventPayload {
                                update: Some(update),
                                watch_closed: None,
                                catalog_changed: None,
                            },
                            true,
                        ) {
                            return;
                        }
                    }
                    Some(crate::RoutedEvent::RunPhaseChanged { running, .. }) => {
                        let run_phase = if running {
                            whalerein_proto::RunPhase::Running as i32
                        } else {
                            whalerein_proto::RunPhase::Idle as i32
                        };
                        let history_head = registry
                            .watch_history_head(&watch_id)
                            .unwrap_or_else(|| "history-start".into());
                        // Advance the revision and record the phase it describes
                        // under one registry lock. `CheckVersions` reads that
                        // stored pair, so it can never pair this revision with
                        // the previous phase (and never samples the adapter).
                        let Some(revision) = registry.advance_watch_state(&watch_id, run_phase)
                        else {
                            // The watch was released (unwatch, replacement or
                            // revocation) before this queued transition was
                            // projected; nothing is listening any more.
                            continue;
                        };
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::State(
                                whalerein_proto::SessionState {
                                    session: Some(session.clone()),
                                    live_epoch: live_epoch.clone(),
                                    revision,
                                    history_head,
                                    run_phase,
                                    questions: None,
                                    projection_id: super::WATCH_PROJECTION.into(),
                                },
                            )),
                        };
                        if !emit(
                            whalerein_proto::EventPayload {
                                update: Some(update),
                                watch_closed: None,
                                catalog_changed: None,
                            },
                            false,
                        ) {
                            return;
                        }
                    }
                    Some(
                        crate::RoutedEvent::HistoryReset { reason, .. }
                        | crate::RoutedEvent::Gap { reason, .. },
                    ) => {
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::Reset(
                                whalerein_proto::HistoryReset { reason },
                            )),
                        };
                        if !emit(whalerein_proto::EventPayload {
                            update: Some(update),
                            watch_closed: None,
                            catalog_changed: None,
                        }, false) {
                            return;
                        }
                        // A source gap or projection reset can hide a
                        // `RunPhaseChanged` frame (for example the turn-end
                        // transition). `CheckVersions` answers from the
                        // registry's stored pair and never samples the adapter,
                        // so resample the authoritative phase once after the
                        // Reset; on an unreadable adapter keep the previous
                        // phase instead of fabricating Idle. The read is
                        // bounded inside `session_run_phase`.
                        if let Ok(running) =
                            hub.session_run_phase(&device, &public_session).await
                        {
                            let run_phase = if running {
                                whalerein_proto::RunPhase::Running as i32
                            } else {
                                whalerein_proto::RunPhase::Idle as i32
                            };
                            let Some((_, stored_phase)) =
                                registry.watch_state_snapshot(&watch_id)
                            else {
                                // The watch was released while the phase was
                                // being resampled; nothing is listening.
                                continue;
                            };
                            if stored_phase != run_phase {
                                let history_head = registry
                                    .watch_history_head(&watch_id)
                                    .unwrap_or_else(|| "history-start".into());
                                let Some(revision) =
                                    registry.advance_watch_state(&watch_id, run_phase)
                                else {
                                    continue;
                                };
                                let update = whalerein_proto::SessionUpdate {
                                    watch_id: watch_id.clone(),
                                    session: Some(session.clone()),
                                    payload: Some(whalerein_proto::session_update::Payload::State(
                                        whalerein_proto::SessionState {
                                            session: Some(session.clone()),
                                            live_epoch: live_epoch.clone(),
                                            revision,
                                            history_head,
                                            run_phase,
                                            questions: None,
                                            projection_id: super::WATCH_PROJECTION.into(),
                                        },
                                    )),
                                };
                                if !emit(whalerein_proto::EventPayload {
                                    update: Some(update),
                                    watch_closed: None,
                                    catalog_changed: None,
                                }, false) {
                                    return;
                                }
                            }
                        }
                    }
                    Some(crate::RoutedEvent::SessionWithdrawn { .. }) => {
                        // The session ended, so its staged authority is dead
                        // even if its signed expiry has not passed yet.
                        session_authorities
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&session.session_id);
                        let _ = emit(whalerein_proto::EventPayload {
                            update: None,
                            watch_closed: Some(whalerein_proto::WatchClosed {
                                watch_id: watch_id.clone(),
                                session: Some(session.clone()),
                                reason: "session_deleted".into(),
                            }),
                            catalog_changed: None,
                        }, false);
                        return;
                    }
                    None => {
                        // The source watch stream ended without an explicit
                        // `SessionWithdrawn` (the owning product process exited
                        // or restarted, its adapter connection dropped, or a
                        // watcher was lost). That is a transport/source
                        // interruption, not proof the session was deleted:
                        // emit a Reset so the device resynchronizes and
                        // reconnects instead of mapping the end to a terminal,
                        // non-reconnectable `SessionDeleted`. Only the explicit
                        // `SessionWithdrawn` arm above may send a terminal
                        // `watch_closed`.
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::Reset(
                                whalerein_proto::HistoryReset {
                                    reason: "source_watch_ended".into(),
                                },
                            )),
                        };
                        let _ = emit(whalerein_proto::EventPayload {
                            update: Some(update),
                            watch_closed: None,
                            catalog_changed: None,
                        }, false);
                        return;
                    }
                    Some(
                        crate::RoutedEvent::ApprovalRequested { .. }
                        | crate::RoutedEvent::ApprovalResolved { .. },
                    ) => {
                        let history_head = registry
                            .watch_history_head(&watch_id)
                            .unwrap_or_else(|| "history-start".into());
                        let Some((revision, run_phase)) =
                            registry.advance_watch_revision(&watch_id)
                        else {
                            continue;
                        };
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::State(
                                whalerein_proto::SessionState {
                                    session: Some(session.clone()),
                                    live_epoch: live_epoch.clone(),
                                    revision,
                                    history_head,
                                    run_phase,
                                    questions: None,
                                    projection_id: super::WATCH_PROJECTION.into(),
                                },
                            )),
                        };
                        if !emit(
                            whalerein_proto::EventPayload {
                                update: Some(update),
                                watch_closed: None,
                                catalog_changed: None,
                            },
                            false,
                        ) {
                            return;
                        }
                    }
                    Some(
                        crate::RoutedEvent::QuestionsChanged { .. }
                        | crate::RoutedEvent::QuestionRequested { .. }
                        | crate::RoutedEvent::QuestionResolved { .. },
                    ) => {
                        if registry.watch_question_interest(&watch_id) {
                            let descriptor =
                                question::question_descriptor_for(&hub, &device, &public_session)
                                    .await;
                            let update = whalerein_proto::SessionUpdate {
                                watch_id: watch_id.clone(),
                                session: Some(session.clone()),
                                payload: Some(
                                    whalerein_proto::session_update::Payload::Questions(descriptor),
                                ),
                            };
                            if !emit(
                                whalerein_proto::EventPayload {
                                    update: Some(update),
                                    watch_closed: None,
                                    catalog_changed: None,
                                },
                                false,
                            ) {
                                return;
                            }
                        }
                    }
                    Some(
                        // Catalog-level session updates are broadcast through
                        // the catalog hint channel rather than a per-session watch.
                        crate::RoutedEvent::SessionUpserted { .. }
                        // Pending queue mutations are read via explicit queue
                        // operations; no watch wire payload exists yet.
                        | crate::RoutedEvent::QueueChanged { .. },
                    ) => {}
                }
            }
        }
    }
}

pub(crate) fn question_batch(
    question: crate::RoutedQuestion,
    stamp: &whalerein_proto::QuestionStamp,
) -> whalerein_proto::QuestionBatch {
    let options = question
        .options
        .into_iter()
        .map(|option| whalerein_proto::QuestionOption {
            label: option.label,
            description: None,
        })
        .collect();
    whalerein_proto::QuestionBatch {
        session_id: question.session.as_str().to_string(),
        batch_id: question.question_id.as_str().to_string(),
        source_epoch: stamp.observation_epoch.clone(),
        version: question.version as u64,
        digest: hex::decode(&question.digest_hex).unwrap_or_default(),
        phase: if question.answered {
            whalerein_proto::QuestionPhase::QuestionSettled as i32
        } else {
            whalerein_proto::QuestionPhase::QuestionOpen as i32
        },
        questions: vec![whalerein_proto::QuestionItem {
            id: question.question_id.as_str().to_string(),
            question: question.prompt,
            detail: None,
            header: None,
            options,
            multi_select: question.answers.is_some_and(|answers| answers > 1),
            intent: None,
        }],
        answerable: !question.answered,
        content_unavailable: false,
    }
}

pub(crate) fn question_stamp(session: &str) -> whalerein_proto::QuestionStamp {
    whalerein_proto::QuestionStamp {
        observation_epoch: format!("questions:{session}"),
        revision: 0,
    }
}

pub(crate) fn proto_approval(approval: crate::RoutedApproval) -> whalerein_proto::Approval {
    use whalerein_proto::{ApprovalDecision, ApprovalState};
    let outcome = approval.outcome.as_deref();
    // A definitive settlement means the native call refused or did not honour
    // the requested decision (or resolved without recording one): the card is
    // terminal and must not report the recorded decision as its state.
    let definitive = matches!(
        outcome,
        Some("rejected" | "denied" | "failed_before_dispatch" | "resolved")
    );
    let recorded = match approval.decision.as_deref() {
        Some("approve") => Some((ApprovalState::Approved, ApprovalDecision::Approve)),
        Some("reject") => Some((ApprovalState::Rejected, ApprovalDecision::Reject)),
        _ => None,
    };
    let (state, decision) = if definitive {
        (ApprovalState::Unavailable, ApprovalDecision::Unspecified)
    } else if let Some(decided) = recorded {
        // `confirmed`/`admitted` keep the requested decision, as do `unknown`
        // (uncertain settlement), legacy rows without an outcome, and a
        // decision recorded before the wall-clock expiry passed.
        decided
    } else if outcome.is_some() && outcome != Some("admitted") {
        // Other terminal outcomes without a decision (e.g. a native
        // resolution recorded while the request was pending).
        (ApprovalState::Unavailable, ApprovalDecision::Unspecified)
    } else if approval.expires_at_unix_ms <= crate::util::now_unix_ms() {
        (ApprovalState::Expired, ApprovalDecision::Unspecified)
    } else {
        (ApprovalState::Pending, ApprovalDecision::Unspecified)
    };
    whalerein_proto::Approval {
        approval_id: approval.approval_id.as_str().to_string(),
        session_id: approval.session.as_str().to_string(),
        tool_name: approval.tool_name,
        call_id: approval.call_id,
        reason: approval.reason,
        digest: hex::decode(&approval.digest_hex).unwrap_or_default(),
        version: approval.version,
        expires_at_unix_ms: approval.expires_at_unix_ms,
        state: state as i32,
        decision: decision as i32,
        instance_id: approval.instance,
        review_availability: whalerein_proto::ApprovalReviewAvailability::ApprovalReviewUnavailable
            as i32,
        ..Default::default()
    }
}

pub(crate) fn role_code(role: &str) -> i32 {
    use whalerein_proto::MessageRole;
    match role {
        "user" => MessageRole::User as i32,
        "assistant" => MessageRole::Assistant as i32,
        "tool" => MessageRole::Tool as i32,
        "notice" => MessageRole::Notice as i32,
        _ => MessageRole::Unspecified as i32,
    }
}

pub(crate) fn map_operation(
    payload: request_payload::Payload,
) -> Result<(OperationKind, OperationTarget, OperationPayload), (ErrorCode, String)> {
    use request_payload::Payload as P;
    let agent = |id: String| {
        if id.is_empty() {
            return Err((ErrorCode::InvalidArgument, "agent_id is required".into()));
        }
        Ok(OperationTarget::Instance(id))
    };
    let session = |id: &str| {
        PublicSessionId::from_hex(id)
            .map(OperationTarget::Session)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))
    };
    match payload {
        P::SendMessage(send) => {
            if send.images.len() > 5 {
                return Err((
                    ErrorCode::InvalidArgument,
                    "at most five images may be attached".into(),
                ));
            }
            let total: usize = send.images.iter().map(|image| image.data.len()).sum();
            if total > 8 * 1024 * 1024
                || send
                    .images
                    .iter()
                    .any(|image| !image.media_type.starts_with("image/") || image.data.is_empty())
            {
                return Err((
                    ErrorCode::InvalidArgument,
                    "invalid image attachment".into(),
                ));
            }
            // Attachment bounds are checked before anything is fetched,
            // decrypted or staged. A part over its bound is a deterministic
            // payload failure (contract §0), never a silent drop.
            if send.uploaded_files.len() > MAX_UPLOADED_FILES {
                return Err((
                    ErrorCode::PayloadTooLarge,
                    "at most five uploaded files may be attached".into(),
                ));
            }
            for uploaded in &send.uploaded_files {
                let Some(object) = uploaded.object.as_ref() else {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "uploaded file reference is missing its object".into(),
                    ));
                };
                if object.key.len() != 32 || object.nonce.len() != 12 {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "uploaded file seal is malformed".into(),
                    ));
                }
                if object.plaintext_bytes > MAX_UPLOADED_PLAINTEXT_BYTES
                    || object.object.as_ref().is_none_or(|reference| {
                        reference.ciphertext_bytes > MAX_UPLOADED_CIPHERTEXT_BYTES
                    })
                {
                    return Err((
                        ErrorCode::PayloadTooLarge,
                        "uploaded file exceeds the attachment bound".into(),
                    ));
                }
            }
            if send.inline_files.len() > MAX_INLINE_FILES {
                return Err((
                    ErrorCode::PayloadTooLarge,
                    "at most four inline files may be attached".into(),
                ));
            }
            let inline_total: u64 = send
                .inline_files
                .iter()
                .map(|file| file.data.len() as u64)
                .sum();
            if inline_total > MAX_INLINE_BYTES
                || send
                    .inline_files
                    .iter()
                    .any(|file| file.data.is_empty() || file.data.len() as u64 > MAX_INLINE_BYTES)
            {
                return Err((
                    ErrorCode::PayloadTooLarge,
                    "inline file exceeds the attachment bound".into(),
                ));
            }
            if send.remote_refs.len() > MAX_REMOTE_REFS {
                return Err((
                    ErrorCode::PayloadTooLarge,
                    "at most twenty remote references may be attached".into(),
                ));
            }
            for reference in &send.remote_refs {
                if reference.path.trim().is_empty() {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "remote reference path is empty".into(),
                    ));
                }
                if !matches!(
                    whalerein_proto::RemoteEntryKind::try_from(reference.kind),
                    Ok(whalerein_proto::RemoteEntryKind::File)
                        | Ok(whalerein_proto::RemoteEntryKind::Directory)
                ) {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "remote reference kind is invalid".into(),
                    ));
                }
            }
            let target = session(&send.session_id)?;
            let mode = match whalerein_proto::DeliveryMode::try_from(send.delivery_mode) {
                Ok(whalerein_proto::DeliveryMode::StartIfIdle) => crate::DeliveryMode::StartIfIdle,
                Ok(whalerein_proto::DeliveryMode::Steer) => crate::DeliveryMode::Steer,
                Ok(
                    whalerein_proto::DeliveryMode::EnqueueAfterRun
                    | whalerein_proto::DeliveryMode::Unspecified,
                ) => crate::DeliveryMode::EnqueueAfterRun,
                Err(_) => return Err((ErrorCode::InvalidArgument, "invalid delivery mode".into())),
            };
            Ok((
                OperationKind::Send,
                target,
                OperationPayload::Deliver {
                    text: send.text,
                    mode,
                    // The transport resolves local files and Host path
                    // references after this validation, before the operation is
                    // admitted to the journal.
                    files: Vec::new(),
                    remote_refs: Vec::new(),
                    images: send
                        .images
                        .into_iter()
                        .map(|image| crate::InputImage {
                            media_type: image.media_type,
                            name: image.name,
                            data: image.data,
                        })
                        .collect(),
                },
            ))
        }
        P::Interrupt(interrupt) => Ok((
            OperationKind::Interrupt,
            session(&interrupt.session_id)?,
            OperationPayload::Interrupt { turn: None },
        )),
        P::ResolveApproval(resolve) => {
            let id = PublicApprovalId::from_hex(&resolve.approval_id)
                .map_err(|_| (ErrorCode::InvalidArgument, "invalid approval id".into()))?;
            let decision = match whalerein_proto::ApprovalDecision::try_from(resolve.decision) {
                Ok(whalerein_proto::ApprovalDecision::Approve) => crate::Decision::Approve,
                Ok(whalerein_proto::ApprovalDecision::Reject) => crate::Decision::Reject,
                _ => return Err((ErrorCode::InvalidArgument, "invalid decision".into())),
            };
            Ok((
                OperationKind::Approve,
                OperationTarget::Auto,
                OperationPayload::Approval {
                    public_id: id,
                    decision,
                    digest_hex: hex::encode(resolve.expected_digest),
                    version: resolve.expected_version,
                },
            ))
        }
        P::ReadPendingQueue(read) => Ok((
            OperationKind::QueueList,
            session(&read.session_id)?,
            OperationPayload::QueueList,
        )),
        P::UpdatePendingQueue(update) => {
            let action = whalerein_proto::QueueAction::try_from(update.action)
                .map_err(|_| (ErrorCode::InvalidArgument, "invalid queue action".into()))?;
            match action {
                whalerein_proto::QueueAction::Edit
                | whalerein_proto::QueueAction::Remove
                | whalerein_proto::QueueAction::Promote => {
                    let target = session(&update.session_id)?;
                    let payload = match action {
                        whalerein_proto::QueueAction::Edit => OperationPayload::QueueEdit {
                            item: update.item_id,
                            text: update.text,
                        },
                        whalerein_proto::QueueAction::Remove => OperationPayload::QueueRemove {
                            item: update.item_id,
                        },
                        whalerein_proto::QueueAction::Promote => OperationPayload::QueuePromote {
                            item: update.item_id,
                        },
                        _ => unreachable!(),
                    };
                    let kind = match action {
                        whalerein_proto::QueueAction::Edit => OperationKind::QueueEdit,
                        whalerein_proto::QueueAction::Remove => OperationKind::QueueRemove,
                        whalerein_proto::QueueAction::Promote => OperationKind::QueuePromote,
                        _ => unreachable!(),
                    };
                    Ok((kind, target, payload))
                }
                _ => Err((ErrorCode::InvalidArgument, "invalid queue action".into())),
            }
        }
        P::ReadHistory(read) => {
            let target = session(&read.session_id)?;
            let cursor = if !read.after_cursor.is_empty() {
                Some(crate::HistoryCursor(read.after_cursor))
            } else if !read.continuation.is_empty() {
                Some(crate::HistoryCursor(read.continuation))
            } else {
                read.page
                    .map(|page| page.before_cursor)
                    .filter(|cursor| !cursor.is_empty())
                    .map(crate::HistoryCursor)
            };
            Ok((
                OperationKind::ReadHistory,
                target,
                OperationPayload::ReadHistory {
                    cursor,
                    cut: (!read.cut_cursor.is_empty())
                        .then_some(crate::HistoryCursor(read.cut_cursor)),
                    // An exact read needs a page wide enough to contain the
                    // target; the response is filtered back to one message.
                    limit: if read.exact.is_some() || read.max_messages == 0 {
                        100
                    } else {
                        read.max_messages as usize
                    },
                    max_bytes: read.max_bytes as usize,
                    exact: read.exact.map(|exact| exact.message_id),
                },
            ))
        }
        P::AnswerQuestion(answer) => {
            let target = session(&answer.session_id)?;
            Ok((
                OperationKind::AnswerQuestion,
                target,
                OperationPayload::BatchQuestion(question::parse_answer(answer)?),
            ))
        }
        P::CancelQuestion(cancel) => {
            let target = session(&cancel.session_id)?;
            Ok((
                OperationKind::AnswerQuestion,
                target,
                OperationPayload::CancelBatchQuestion(question::parse_cancel(cancel)?),
            ))
        }
        P::ListModels(models) => Ok((
            OperationKind::ListModels,
            agent(models.agent_id)?,
            OperationPayload::ListModels,
        )),
        P::ListComposerCommands(list) => {
            let target = agent(list.agent_id)?;
            // The session scope is optional; an empty value means the
            // instance-wide catalog. A non-empty value must be a public alias
            // the Hub can resolve before dispatch.
            let session = if list.session_id.trim().is_empty() {
                None
            } else {
                Some(
                    crate::PublicSessionId::from_hex(&list.session_id)
                        .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?,
                )
            };
            Ok((
                OperationKind::ListComposerCommands,
                target,
                OperationPayload::ListComposerCommands { session },
            ))
        }
        P::SelectSessionModel(select) => {
            // ListSessions treats a blank selector as absent. Preserve that
            // normalization so blank and omitted selectors are identical here.
            let instance_id = select
                .instance_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let model = if select.provider.is_empty() {
                select.model
            } else {
                format!("{}/{}", select.provider, select.model)
            };
            Ok((
                OperationKind::SetModel,
                session(&select.session_id)?,
                OperationPayload::SetModel {
                    model,
                    effort: select.effort,
                    instance_id,
                },
            ))
        }
        P::ForkSession(fork) => Ok((
            OperationKind::Fork,
            session(&fork.session_id)?,
            OperationPayload::Fork { from_turn: None },
        )),
        P::CreateSession(create) => {
            let target = agent(create.agent_id)?;
            Ok((
                OperationKind::CreateSession,
                target,
                OperationPayload::Create {
                    preferred_session: create
                        .preferred_session_id
                        .as_deref()
                        .map(PublicSessionId::from_hex)
                        .transpose()
                        .map_err(|_| {
                            (
                                ErrorCode::InvalidArgument,
                                "invalid preferred session id".into(),
                            )
                        })?,
                    cwd: create.cwd,
                    workspace: create.workspace_id,
                    preset: create.agent_preset,
                },
            ))
        }
        _ => Err((
            ErrorCode::UnsupportedCapability,
            "operation is not served by this Host".into(),
        )),
    }
}

/// Metric kind for a query served directly by the router rather than through
/// [`HostRouter::operation`]. Routed operations return `None` here so they are
/// counted exactly once, next to their durable receipt.
pub(crate) fn direct_operation_kind(payload: &RequestPayload) -> Option<OperationKind> {
    use request_payload::Payload as P;
    match payload.payload.as_ref()? {
        P::ListSources(_) => Some(OperationKind::ListInstances),
        P::ListSessions(_) => Some(OperationKind::ListSessions),
        P::GetRuntimeSnapshot(_) | P::GetSession(_) | P::CheckVersions(_) => {
            Some(OperationKind::ReadState)
        }
        P::GetCommandResult(_) => Some(OperationKind::ReadState),
        P::ReadSessionModel(_) => Some(OperationKind::ReadModel),
        P::ReadMessageReply(_) => Some(OperationKind::ReadMessageReply),
        P::WatchSession(_) | P::UnwatchSession(_) => Some(OperationKind::Watch),
        P::WaitSession(_) => Some(OperationKind::Wait),
        P::ReadWaitState(_) => Some(OperationKind::ReadState),
        P::ListApprovals(_) | P::GetApproval(_) => Some(OperationKind::Approve),
        P::ListQuestions(_)
        | P::GetQuestion(_)
        | P::CancelQuestionAnswer(_)
        | P::CancelQuestion(_) => Some(OperationKind::AnswerQuestion),
        P::OpenAttachment(_) => Some(OperationKind::AttachmentOpen),
        // Remote browser reads and one directory creation are Host-level
        // queries served by the router directly: they are accounted as
        // read-state traffic, never as a durable Agent operation.
        P::ListDirectory(_) | P::SearchWorkspaceFiles(_) | P::CreateDirectory(_) => {
            Some(OperationKind::ReadState)
        }
        _ => None,
    }
}

/// Map a typed error to the operation outcome it represents. A denial and a
/// stale/busy conflict must still be counted.
pub(crate) fn outcome_for_error_code(code: ErrorCode) -> OperationOutcome {
    match code {
        ErrorCode::Forbidden | ErrorCode::Unauthorized => OperationOutcome::Denied,
        ErrorCode::Unavailable => OperationOutcome::Unknown,
        ErrorCode::Internal | ErrorCode::Unspecified => OperationOutcome::Failed,
        _ => OperationOutcome::Rejected,
    }
}

/// Map the durable receipt state to one terminal outcome.
pub(crate) fn outcome_for_receipt_state(state: ReceiptState) -> OperationOutcome {
    match state {
        ReceiptState::Confirmed => OperationOutcome::Confirmed,
        ReceiptState::Rejected => OperationOutcome::Rejected,
        ReceiptState::Denied => OperationOutcome::Denied,
        ReceiptState::FailedBeforeDispatch => OperationOutcome::Failed,
        ReceiptState::Admitted | ReceiptState::Unknown => OperationOutcome::Unknown,
    }
}

/// Detail text legacy Hosts emit for a missing Device channel. Access matches
/// this exact string as a pre-dispatch channel failure, so the bytes are a
/// rolling-compatibility wire contract: never change them without updating
/// `proto/v1/WIRE.md` and the Access matcher together.
pub(crate) const LEGACY_CHANNEL_NOT_INSTALLED_DETAIL: &str = "channel is not installed";

pub(crate) fn channel_error(error: RegistryError) -> (ErrorCode, String) {
    match error {
        RegistryError::UnknownChannel => (
            ErrorCode::Unauthorized,
            LEGACY_CHANNEL_NOT_INSTALLED_DETAIL.into(),
        ),
        RegistryError::DeviceMismatch => (ErrorCode::Forbidden, "channel device mismatch".into()),
        RegistryError::MissingGrant => (ErrorCode::Unauthorized, "channel has no grant".into()),
        RegistryError::ChannelConflict => (ErrorCode::Conflict, "channel already installed".into()),
        RegistryError::StalePresence => (
            ErrorCode::Forbidden,
            "device went offline during handshake".into(),
        ),
    }
}

pub(crate) fn parse_session(id: String) -> Result<crate::PublicSessionId, (ErrorCode, String)> {
    crate::PublicSessionId::from_hex(id)
        .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))
}

pub(crate) fn hub_error(error: HubError) -> (ErrorCode, String) {
    match error {
        HubError::Unauthorized => (ErrorCode::Unauthorized, "device unauthorized".into()),
        HubError::ProtocolMismatch { .. } => (
            ErrorCode::ProtocolVersionIncompatible,
            "protocol version incompatible".into(),
        ),
        HubError::SourceUnauthorized => (ErrorCode::Unauthorized, error.to_string()),
        HubError::SourceResponseTooLarge => (ErrorCode::PayloadTooLarge, error.to_string()),
        HubError::RecoveryRequired => (
            ErrorCode::Unauthorized,
            "device key changed; pair again".into(),
        ),
        HubError::Revoked => (ErrorCode::Forbidden, "device grant revoked".into()),
        HubError::RightDenied => (ErrorCode::Forbidden, "right denied".into()),
        HubError::NotChecked => (ErrorCode::Forbidden, "instance not checked".into()),
        HubError::ScopeDenied => (ErrorCode::Forbidden, "scope denied".into()),
        HubError::SelectionRequired => (ErrorCode::SelectionRequired, "selection required".into()),
        HubError::InstanceUnavailable => (
            ErrorCode::InstanceUnavailable,
            "instance unavailable".into(),
        ),
        HubError::InstanceNotFound => (ErrorCode::NotFound, "Agent not found".into()),
        HubError::AgentConflict => (
            ErrorCode::Conflict,
            "Agent has conflicting live processes".into(),
        ),
        HubError::Offline | HubError::IdentityUnstable => {
            (ErrorCode::Unavailable, "Agent unavailable".into())
        }
        HubError::InvalidRequest(detail) => (ErrorCode::InvalidArgument, detail),
        HubError::SessionNotFound => (ErrorCode::NotFound, "session not found".into()),
        HubError::ApprovalNotFound => (ErrorCode::NotFound, "approval not found".into()),
        HubError::QuestionNotFound => (ErrorCode::NotFound, "question not found".into()),
        HubError::AttachmentNotFound => (ErrorCode::NotFound, "attachment not found".into()),
        HubError::ApprovalGuardMismatch => (ErrorCode::Conflict, "approval guard mismatch".into()),
        HubError::StaleTarget => (ErrorCode::Conflict, "stale target".into()),
        HubError::OperationConflict(_) => (
            ErrorCode::PayloadDigestMismatch,
            "operation id was reused with a different payload".into(),
        ),
        HubError::Expired => (ErrorCode::Expired, "expired".into()),
        HubError::Unsupported => (ErrorCode::UnsupportedCapability, "unsupported".into()),
        HubError::Busy => (ErrorCode::Conflict, "busy".into()),
        // A direct attachment rejection is a deterministic scope outcome, not
        // a local failure: the same native read will fail again, so clients
        // must not retry it. The canonical `scope_denied` detail matches the
        // adapter outcome path (and `error_code_for`), so an immediate reply
        // and a durable duplicate select the same non-retryable code.
        HubError::AttachmentRejected(_) => (ErrorCode::Forbidden, "scope_denied".into()),
        other => (ErrorCode::Internal, other.to_string()),
    }
}

pub(crate) fn error_code_for(detail: Option<&str>) -> ErrorCode {
    // A canonical rejection detail may append a safe diagnostic suffix after
    // ": ". Only the canonical prefix selects the wire class, so immediate
    // replies and journaled duplicates agree with durable recovery.
    let detail = detail.map(|detail| {
        detail
            .split_once(": ")
            .map_or(detail, |(canonical, _)| canonical)
    });
    match detail {
        Some("selection_required") => ErrorCode::SelectionRequired,
        Some("instance_unavailable") => ErrorCode::InstanceUnavailable,
        Some("instance_offline") => ErrorCode::Unavailable,
        Some("agent_conflict") => ErrorCode::Conflict,
        Some("busy") => ErrorCode::Conflict,
        Some("conflict") => ErrorCode::Conflict,
        Some("invalid_request") => ErrorCode::InvalidArgument,
        Some("payload_too_large") => ErrorCode::PayloadTooLarge,
        Some("capability_missing" | "unsupported" | "unsupported_capability") => {
            ErrorCode::UnsupportedCapability
        }
        Some("instance_not_checked") | Some("scope_denied") | Some("right_denied") => {
            ErrorCode::Forbidden
        }
        // A command whose grant was revoked is an authorization outcome: the
        // Device must re-authenticate, not retry an internal failure.
        Some("grant_revoked") => ErrorCode::Forbidden,
        Some("protocol_mismatch") => ErrorCode::ProtocolVersionIncompatible,
        Some("approval_guard_mismatch") => ErrorCode::ApprovalVersionMismatch,
        // A second decision on a question is a state conflict, not an internal
        // failure. Approval resolves use the dedicated code above instead.
        Some("already_decided") | Some("already_answered") => ErrorCode::Conflict,
        Some("approval_expired") => ErrorCode::ApprovalExpired,
        Some("approval_already_resolved") => ErrorCode::ApprovalAlreadyResolved,
        Some("approval_unavailable") => ErrorCode::ApprovalUnavailable,
        Some("approval_not_found")
        | Some("question_not_found")
        | Some("session_not_found")
        | Some("instance_not_found")
        | Some("not_found") => ErrorCode::NotFound,
        Some("stale_target") | Some(TARGET_CHANGED_BEFORE_DISPATCH) => ErrorCode::Conflict,
        Some("expired") => ErrorCode::Expired,
        _ => ErrorCode::Internal,
    }
}

pub(crate) fn source_capabilities(operations: &[String]) -> whalerein_proto::SourceCapabilities {
    let has = |name: &str| operations.iter().any(|operation| operation == name);
    whalerein_proto::SourceCapabilities {
        history: has("read_history"),
        resumable_history: has("read_history"),
        live_text: has("live_text"),
        interrupt: has("interrupt"),
        approvals: has("approve"),
        delivery_modes: if !has("send") {
            Vec::new()
        } else if has("queue_list") {
            vec![
                whalerein_proto::DeliveryMode::StartIfIdle as i32,
                whalerein_proto::DeliveryMode::EnqueueAfterRun as i32,
                whalerein_proto::DeliveryMode::Steer as i32,
            ]
        } else {
            vec![whalerein_proto::DeliveryMode::StartIfIdle as i32]
        },
        live_reasoning: has("live_reasoning"),
        tool_activity: has("tool_activity"),
        conversation_notices: has("conversation_notices"),
        attachments: has("attachment_open"),
        history_page: has("read_history"),
        history_exact: has("history_exact") || has("read_message_reply"),
        send_followup: has("send") && has("queue_list"),
        model_selection: has("set_model"),
        model_catalog: has("list_models"),
        model_read: has("read_model"),
        pending_queue_read: has("queue_list"),
        pending_queue_edit: has("queue_edit"),
        pending_queue_remove: has("queue_remove"),
        pending_queue_steer: has("queue_promote"),
        questions_read: has("questions_read") || has("answer_question"),
        questions_answer_open: has("answer_question"),
        questions_answer_continued: has("questions_answer_continued"),
        session_fork: has("fork"),
        session_create: has("create_session"),
    }
}

pub(crate) fn host_capabilities() -> whalerein_proto::CapabilitySet {
    use whalerein_proto::Capability;
    whalerein_proto::CapabilitySet {
        capabilities: vec![
            Capability::Sessions as i32,
            Capability::Events as i32,
            Capability::Messages as i32,
            Capability::Approvals as i32,
            Capability::Interrupt as i32,
            Capability::Sync as i32,
            Capability::Snapshot as i32,
        ],
        protocol_version: APPLICATION_PROTOCOL,
    }
}

/// Remote filesystem page bounds. Kept behind a function so a future operator
/// configuration has exactly one place to change.
pub(crate) fn remote_fs_limits() -> crate::remote_fs::RemoteFsLimits {
    crate::remote_fs::RemoteFsLimits::default()
}

/// Map one typed filesystem failure onto the stable wire error taxonomy
/// (contract §0). The detail text never contains a path.
pub(crate) fn remote_fs_error(error: crate::remote_fs::RemoteFsError) -> (ErrorCode, String) {
    use crate::remote_fs::RemoteFsError;
    match error {
        RemoteFsError::PermissionDenied => (ErrorCode::Forbidden, "path is not readable".into()),
        RemoteFsError::NotFound => (ErrorCode::NotFound, "path not found".into()),
        RemoteFsError::Conflict => (ErrorCode::Conflict, "directory already exists".into()),
        RemoteFsError::InvalidArgument => {
            (ErrorCode::InvalidArgument, "invalid path or name".into())
        }
        RemoteFsError::Io => (ErrorCode::Internal, "filesystem failure".into()),
    }
}

/// Resolve one `ListDirectory` request into filesystem policy options.
pub(crate) fn list_directory_options(
    request: &whalerein_proto::ListDirectory,
) -> Result<crate::remote_fs::ListOptions, (ErrorCode, String)> {
    use crate::remote_fs::{ListOptions, RemoteFilter};
    let filter = match whalerein_proto::RemoteDirectoryFilter::try_from(request.filter) {
        Ok(whalerein_proto::RemoteDirectoryFilter::All) => RemoteFilter::All,
        Ok(whalerein_proto::RemoteDirectoryFilter::Images) => RemoteFilter::Images,
        Ok(whalerein_proto::RemoteDirectoryFilter::Directories) => RemoteFilter::Directories,
        Err(_) => {
            return Err((
                ErrorCode::InvalidArgument,
                "invalid directory filter".into(),
            ))
        }
    };
    Ok(ListOptions {
        include_hidden: request.include_hidden,
        filter,
        limit: remote_fs_limits().list_limit(request.limit),
        cursor: request.cursor.clone(),
    })
}

/// Resolve one `SearchWorkspaceFiles` request into filesystem policy options.
pub(crate) fn search_workspace_options(
    request: &whalerein_proto::SearchWorkspaceFiles,
) -> crate::remote_fs::SearchOptions {
    crate::remote_fs::SearchOptions {
        include_hidden: request.include_hidden,
        limit: remote_fs_limits().search_limit(request.limit),
    }
}

/// Display-safe UTF-8 for one Host path. Entry paths are already validated as
/// UTF-8 by `remote_fs`; a canonical root may still be non-UTF-8, so lossy is
/// the honest projection.
pub(crate) fn path_string(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(crate) fn proto_remote_entry(
    entry: crate::remote_fs::DirEntryView,
) -> whalerein_proto::RemoteFsEntry {
    use crate::remote_fs::RemoteEntryKindWire;
    whalerein_proto::RemoteFsEntry {
        name: entry.name,
        full_path: entry.full_path,
        relative_path: entry.relative_path,
        kind: match entry.kind {
            RemoteEntryKindWire::Directory => whalerein_proto::RemoteEntryKind::Directory as i32,
            RemoteEntryKindWire::File => whalerein_proto::RemoteEntryKind::File as i32,
            RemoteEntryKindWire::Image => whalerein_proto::RemoteEntryKind::Image as i32,
        },
        is_hidden: entry.is_hidden,
        size_bytes: entry.size_bytes,
    }
}

pub(crate) fn proto_directory_listing(
    page: crate::remote_fs::DirectoryPage,
    home_path: Option<String>,
) -> whalerein_proto::DirectoryListing {
    whalerein_proto::DirectoryListing {
        canonical_path: path_string(&page.canonical_path),
        home_path: home_path.unwrap_or_default(),
        parent_path: page.parent_path.as_deref().map(path_string),
        entries: page.entries.into_iter().map(proto_remote_entry).collect(),
        total_count: page.total_count,
        truncated: page.truncated,
        next_cursor: page.next_cursor,
    }
}

pub(crate) fn proto_workspace_search_result(
    page: crate::remote_fs::SearchPage,
) -> whalerein_proto::WorkspaceSearchResult {
    whalerein_proto::WorkspaceSearchResult {
        canonical_root: path_string(&page.canonical_root),
        entries: page.entries.into_iter().map(proto_remote_entry).collect(),
        truncated: page.truncated,
    }
}

pub(crate) fn proto_composer_command_catalog(
    commands: Vec<crate::ComposerCommand>,
) -> whalerein_proto::ComposerCommandCatalog {
    use crate::ComposerCommandKind as Kind;
    whalerein_proto::ComposerCommandCatalog {
        entries: commands
            .into_iter()
            .map(|command| whalerein_proto::ComposerCommandEntry {
                id: command.id,
                trigger_name: command.trigger_name,
                description: command.description,
                kind: match command.kind {
                    Kind::Command => whalerein_proto::ComposerCommandKind::Command as i32,
                    Kind::Skill => whalerein_proto::ComposerCommandKind::Skill as i32,
                },
                instant: command.instant,
            })
            .collect(),
    }
}

/// Resolve the Host home directory into a display path for `DirectoryListing`.
pub(crate) fn home_path_string() -> Option<String> {
    let home = crate::remote_fs::resolve_home()?;
    let canonical = std::fs::canonicalize(&home).unwrap_or(home);
    Some(path_string(&canonical))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_fs_payloads_are_accounted_as_read_state() {
        use request_payload::Payload;
        let payload = |payload| RequestPayload {
            payload: Some(payload),
        };
        let read = [
            Payload::ListDirectory(whalerein_proto::ListDirectory::default()),
            Payload::SearchWorkspaceFiles(whalerein_proto::SearchWorkspaceFiles::default()),
            Payload::CreateDirectory(whalerein_proto::CreateDirectory::default()),
        ];
        for payload in read {
            assert_eq!(
                direct_operation_kind(&RequestPayload {
                    payload: Some(payload.clone())
                }),
                Some(crate::OperationKind::ReadState),
                "{payload:?}"
            );
        }
        // The composer catalog is a routed query counted by the operation path,
        // so the direct accounting must leave it alone.
        assert_eq!(
            direct_operation_kind(&payload(Payload::ListComposerCommands(
                whalerein_proto::ListComposerCommands::default()
            ))),
            None
        );
    }

    #[test]
    fn remote_fs_errors_and_limits_keep_their_contract_values() {
        use crate::remote_fs::RemoteFsError;
        assert_eq!(
            remote_fs_error(RemoteFsError::PermissionDenied).0,
            ErrorCode::Forbidden
        );
        assert_eq!(
            remote_fs_error(RemoteFsError::NotFound).0,
            ErrorCode::NotFound
        );
        assert_eq!(
            remote_fs_error(RemoteFsError::Conflict).0,
            ErrorCode::Conflict
        );
        assert_eq!(
            remote_fs_error(RemoteFsError::InvalidArgument).0,
            ErrorCode::InvalidArgument
        );
        assert_eq!(remote_fs_error(RemoteFsError::Io).0, ErrorCode::Internal);

        let options = list_directory_options(&whalerein_proto::ListDirectory {
            limit: u32::MAX,
            include_hidden: true,
            filter: whalerein_proto::RemoteDirectoryFilter::Images as i32,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(options.limit, 500);
        assert!(options.include_hidden);
        assert_eq!(options.filter, crate::remote_fs::RemoteFilter::Images);
        let default_options =
            list_directory_options(&whalerein_proto::ListDirectory::default()).unwrap();
        assert_eq!(default_options.limit, 200);
        assert_eq!(default_options.filter, crate::remote_fs::RemoteFilter::All);
        let bad_filter = list_directory_options(&whalerein_proto::ListDirectory {
            filter: 99,
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(bad_filter.0, ErrorCode::InvalidArgument);

        let search = search_workspace_options(&whalerein_proto::SearchWorkspaceFiles::default());
        assert_eq!(search.limit, 20);
        let bounded = search_workspace_options(&whalerein_proto::SearchWorkspaceFiles {
            limit: 1_000,
            include_hidden: true,
            ..Default::default()
        });
        assert_eq!(bounded.limit, 50);
        assert!(bounded.include_hidden);
    }

    #[test]
    fn remote_fs_pages_and_composer_catalogs_map_to_the_wire_shape() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Folder")).unwrap();
        std::fs::write(dir.path().join("photo.png"), b"png").unwrap();
        let page = crate::remote_fs::list_directory(
            dir.path(),
            &crate::remote_fs::ListOptions {
                include_hidden: false,
                filter: crate::remote_fs::RemoteFilter::All,
                limit: 10,
                cursor: None,
            },
        )
        .unwrap();
        let listing = proto_directory_listing(page, Some("/fixture/home".into()));
        assert_eq!(listing.home_path, "/fixture/home");
        assert_eq!(listing.total_count, 2);
        assert!(!listing.truncated);
        assert_eq!(
            listing.entries[0].kind,
            whalerein_proto::RemoteEntryKind::Directory as i32
        );
        assert_eq!(
            listing.entries[1].kind,
            whalerein_proto::RemoteEntryKind::Image as i32
        );
        assert_eq!(listing.entries[1].size_bytes, 3);

        let search = crate::remote_fs::search_workspace(
            dir.path(),
            "photo",
            &crate::remote_fs::SearchOptions {
                include_hidden: false,
                limit: 10,
            },
        )
        .unwrap();
        let result = proto_workspace_search_result(search);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].name, "photo.png");
        assert!(!result.truncated);

        let catalog = proto_composer_command_catalog(vec![
            crate::ComposerCommand {
                id: "compact".into(),
                trigger_name: "compact".into(),
                description: "Compact".into(),
                kind: crate::ComposerCommandKind::Command,
                instant: true,
            },
            crate::ComposerCommand {
                id: "review".into(),
                trigger_name: "review".into(),
                description: "Review".into(),
                kind: crate::ComposerCommandKind::Skill,
                instant: false,
            },
        ]);
        assert_eq!(catalog.entries.len(), 2);
        assert_eq!(
            catalog.entries[0].kind,
            whalerein_proto::ComposerCommandKind::Command as i32
        );
        assert!(catalog.entries[0].instant);
        assert_eq!(
            catalog.entries[1].kind,
            whalerein_proto::ComposerCommandKind::Skill as i32
        );
    }

    #[test]
    fn hub_errors_map_to_stable_wire_codes() {
        let cases = [
            (
                HubError::Unauthorized,
                ErrorCode::Unauthorized,
                "device unauthorized",
            ),
            (
                HubError::ProtocolMismatch {
                    offered: 2,
                    expected: 1,
                },
                ErrorCode::ProtocolVersionIncompatible,
                "protocol version incompatible",
            ),
            (HubError::RightDenied, ErrorCode::Forbidden, "right denied"),
            (
                HubError::AttachmentNotFound,
                ErrorCode::NotFound,
                "attachment not found",
            ),
            (
                HubError::ApprovalGuardMismatch,
                ErrorCode::Conflict,
                "approval guard mismatch",
            ),
            (HubError::Expired, ErrorCode::Expired, "expired"),
            (
                HubError::SelectionRequired,
                ErrorCode::SelectionRequired,
                "selection required",
            ),
            (
                HubError::OperationConflict("op".into()),
                ErrorCode::PayloadDigestMismatch,
                "operation id was reused with a different payload",
            ),
            (
                HubError::InvalidRequest("missing field".into()),
                ErrorCode::InvalidArgument,
                "missing field",
            ),
            (
                HubError::AttachmentRejected("native read failed".into()),
                ErrorCode::Forbidden,
                "scope_denied",
            ),
        ];
        for (error, code, detail) in cases {
            assert_eq!(hub_error(error), (code, detail.to_string()));
        }
        let (code, detail) = hub_error(HubError::Closed);
        assert_eq!(code, ErrorCode::Internal);
        assert_eq!(detail, "hub is closed");
    }

    #[test]
    fn attachment_rejection_is_not_internal_on_immediate_or_durable_paths() {
        let (code, detail) = hub_error(HubError::AttachmentRejected("native read failed".into()));
        assert_eq!(code, ErrorCode::Forbidden);
        assert_ne!(code, ErrorCode::Internal);
        // The immediate reply carries the canonical detail, so a journaled
        // duplicate resolves to the same non-retryable code.
        assert_eq!(error_code_for(Some(&detail)), ErrorCode::Forbidden);
    }

    #[test]
    fn journal_details_map_back_to_stable_wire_codes() {
        let cases = [
            ("selection_required", ErrorCode::SelectionRequired),
            ("instance_unavailable", ErrorCode::InstanceUnavailable),
            ("instance_offline", ErrorCode::Unavailable),
            ("agent_conflict", ErrorCode::Conflict),
            ("busy", ErrorCode::Conflict),
            ("conflict", ErrorCode::Conflict),
            ("invalid_request", ErrorCode::InvalidArgument),
            ("payload_too_large", ErrorCode::PayloadTooLarge),
            ("unsupported", ErrorCode::UnsupportedCapability),
            ("unsupported_capability", ErrorCode::UnsupportedCapability),
            ("capability_missing", ErrorCode::UnsupportedCapability),
            ("scope_denied", ErrorCode::Forbidden),
            ("right_denied", ErrorCode::Forbidden),
            ("grant_revoked", ErrorCode::Forbidden),
            ("protocol_mismatch", ErrorCode::ProtocolVersionIncompatible),
            (
                "approval_guard_mismatch",
                ErrorCode::ApprovalVersionMismatch,
            ),
            ("already_answered", ErrorCode::Conflict),
            ("approval_expired", ErrorCode::ApprovalExpired),
            (
                "approval_already_resolved",
                ErrorCode::ApprovalAlreadyResolved,
            ),
            ("approval_unavailable", ErrorCode::ApprovalUnavailable),
            ("question_not_found", ErrorCode::NotFound),
            ("target_changed_before_dispatch", ErrorCode::Conflict),
            ("expired", ErrorCode::Expired),
        ];
        for (detail, code) in cases {
            assert_eq!(error_code_for(Some(detail)), code, "detail {detail:?}");
        }
        assert_eq!(error_code_for(None), ErrorCode::Internal);
        assert_eq!(error_code_for(Some("unmapped")), ErrorCode::Internal);
    }

    #[test]
    fn canonical_details_keep_their_class_with_a_safe_diagnostic_suffix() {
        let cases = [
            (
                "target_changed_before_dispatch: Agent is offline",
                ErrorCode::Conflict,
            ),
            (
                "target_changed_before_dispatch: instance is not checked by the owner",
                ErrorCode::Conflict,
            ),
            (
                "approval_guard_mismatch: digest changed",
                ErrorCode::ApprovalVersionMismatch,
            ),
            ("stale_target: target replaced", ErrorCode::Conflict),
        ];
        for (detail, code) in cases {
            assert_eq!(error_code_for(Some(detail)), code, "detail {detail:?}");
        }
        assert_eq!(
            error_code_for(Some("unmapped: diagnostic")),
            ErrorCode::Internal
        );
    }

    #[test]
    fn operation_outcomes_keep_denials_and_failures_distinct() {
        assert_eq!(
            outcome_for_error_code(ErrorCode::Forbidden),
            OperationOutcome::Denied
        );
        assert_eq!(
            outcome_for_error_code(ErrorCode::Unauthorized),
            OperationOutcome::Denied
        );
        assert_eq!(
            outcome_for_error_code(ErrorCode::Unavailable),
            OperationOutcome::Unknown
        );
        assert_eq!(
            outcome_for_error_code(ErrorCode::Internal),
            OperationOutcome::Failed
        );
        assert_eq!(
            outcome_for_error_code(ErrorCode::Conflict),
            OperationOutcome::Rejected
        );
        assert_eq!(
            outcome_for_receipt_state(ReceiptState::FailedBeforeDispatch),
            OperationOutcome::Failed
        );
        assert_eq!(
            outcome_for_receipt_state(ReceiptState::Admitted),
            OperationOutcome::Unknown
        );
    }

    #[test]
    fn channel_and_session_errors_keep_their_codes() {
        assert_eq!(
            channel_error(RegistryError::DeviceMismatch),
            (ErrorCode::Forbidden, "channel device mismatch".into())
        );
        assert_eq!(
            channel_error(RegistryError::UnknownChannel),
            (
                ErrorCode::Unauthorized,
                LEGACY_CHANNEL_NOT_INSTALLED_DETAIL.into()
            )
        );
        assert!(matches!(
            parse_session("not-hex".into()),
            Err((ErrorCode::InvalidArgument, _))
        ));
    }

    #[test]
    fn legacy_channel_not_installed_detail_keeps_documented_bytes() {
        // Access classifies this exact detail for rolling compatibility with
        // Hosts that predate the structured channel_replaced code (see
        // proto/v1/WIRE.md); renaming the constant must not change the wire.
        assert_eq!(
            LEGACY_CHANNEL_NOT_INSTALLED_DETAIL,
            "channel is not installed"
        );
    }

    #[test]
    fn session_cursors_round_trip_and_reject_malformed_values() {
        let scope = session_filter_scope(None, "query", Some("/work"), false);
        let digest = "a".repeat(64);
        let cursor = encode_session_cursor(&scope, &digest, "session-1");
        assert_eq!(
            decode_session_cursor(&cursor),
            Some((scope.clone(), digest.clone(), "session-1".into()))
        );
        for malformed in [
            "v2.digest.session".to_string(),
            format!("v1.{scope}.{digest}"),
            format!("v2.{scope}.{}", "a".repeat(63)),
            format!("v2.{scope}.{digest}."),
            format!("v2.{scope}.{digest}.session.1"),
            format!("v2.{}.{digest}", "z".repeat(64)),
        ] {
            assert_eq!(decode_session_cursor(&malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn session_filter_scope_normalizes_query_whitespace_and_case() {
        let compact = session_filter_scope(None, "Alpha   project", Some("/work"), false);
        let spaced = session_filter_scope(None, "  alpha project  ", Some("/work"), false);
        assert_eq!(
            compact, spaced,
            "equivalent query spellings must share one cursor scope"
        );
        assert_ne!(
            compact,
            session_filter_scope(None, "alpha beta", Some("/work"), false)
        );
    }

    #[test]
    fn direct_operation_kinds_and_role_codes_are_stable() {
        let open = RequestPayload {
            payload: Some(request_payload::Payload::OpenAttachment(Default::default())),
        };
        assert_eq!(
            direct_operation_kind(&open),
            Some(OperationKind::AttachmentOpen)
        );
        assert_eq!(direct_operation_kind(&RequestPayload::default()), None);
        assert_eq!(role_code("tool"), whalerein_proto::MessageRole::Tool as i32);
        assert_eq!(
            role_code("unknown"),
            whalerein_proto::MessageRole::Unspecified as i32
        );
    }

    fn routed_approval_for_projection(
        decision: Option<&str>,
        outcome: Option<&str>,
        expires_at_unix_ms: i64,
    ) -> crate::RoutedApproval {
        crate::RoutedApproval {
            approval_id: crate::PublicApprovalId::from_hex("0123456789abcdef0123456789abcdef")
                .expect("approval id"),
            session: crate::PublicSessionId::from_hex("fedcba9876543210fedcba9876543210")
                .expect("session id"),
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms,
            digest_hex: "00".repeat(32),
            instance: "instance-1".into(),
            decision: decision.map(str::to_owned),
            outcome: outcome.map(str::to_owned),
        }
    }

    #[test]
    fn proto_approval_projects_live_pending_and_expired_cards() {
        use whalerein_proto::{ApprovalDecision, ApprovalState};

        let now = crate::util::now_unix_ms();
        let cases = [
            (None, None, now + 60_000, ApprovalState::Pending),
            // AUD-5: an in-flight alias with no recorded decision still reads
            // pending until expiry.
            (None, Some("admitted"), now + 60_000, ApprovalState::Pending),
            (None, None, now - 1_000, ApprovalState::Expired),
            (None, Some("admitted"), now - 1_000, ApprovalState::Expired),
        ];
        for (decision, outcome, expires_at_unix_ms, expected) in cases {
            let card = proto_approval(routed_approval_for_projection(
                decision,
                outcome,
                expires_at_unix_ms,
            ));
            assert_eq!(
                card.state, expected as i32,
                "decision={decision:?} outcome={outcome:?} expires_at={expires_at_unix_ms}"
            );
            assert_eq!(
                card.decision,
                ApprovalDecision::Unspecified as i32,
                "an undecided card must not invent a decision"
            );
        }
    }

    #[test]
    fn proto_approval_keeps_the_recorded_decision_for_confirmed_admitted_unknown_and_legacy() {
        use whalerein_proto::{ApprovalDecision, ApprovalState};

        let now = crate::util::now_unix_ms();
        let cases = [
            (
                "approve",
                Some("confirmed"),
                ApprovalState::Approved,
                ApprovalDecision::Approve,
            ),
            (
                "reject",
                Some("confirmed"),
                ApprovalState::Rejected,
                ApprovalDecision::Reject,
            ),
            (
                "approve",
                Some("admitted"),
                ApprovalState::Approved,
                ApprovalDecision::Approve,
            ),
            (
                "reject",
                Some("admitted"),
                ApprovalState::Rejected,
                ApprovalDecision::Reject,
            ),
            (
                "approve",
                Some("unknown"),
                ApprovalState::Approved,
                ApprovalDecision::Approve,
            ),
            (
                "reject",
                Some("unknown"),
                ApprovalState::Rejected,
                ApprovalDecision::Reject,
            ),
            (
                "approve",
                None,
                ApprovalState::Approved,
                ApprovalDecision::Approve,
            ),
            (
                "reject",
                None,
                ApprovalState::Rejected,
                ApprovalDecision::Reject,
            ),
        ];
        for (decision, outcome, state, wire_decision) in cases {
            let card = proto_approval(routed_approval_for_projection(
                Some(decision),
                outcome,
                now + 60_000,
            ));
            assert_eq!(
                card.state, state as i32,
                "decision={decision} outcome={outcome:?}"
            );
            assert_eq!(
                card.decision, wire_decision as i32,
                "decision={decision} outcome={outcome:?}"
            );
        }
        // Documented residual: a recorded decision still wins after the wall
        // clock passes expiry when no definitive settlement was recorded.
        let expired = proto_approval(routed_approval_for_projection(
            Some("approve"),
            None,
            now - 1_000,
        ));
        assert_eq!(expired.state, ApprovalState::Approved as i32);
        assert_eq!(expired.decision, ApprovalDecision::Approve as i32);
    }

    #[test]
    fn proto_approval_definitive_settlement_overrides_the_recorded_decision() {
        use whalerein_proto::{ApprovalDecision, ApprovalState};

        let now = crate::util::now_unix_ms();
        let cases = [
            ("approve", "rejected"),
            ("reject", "rejected"),
            ("approve", "denied"),
            ("reject", "denied"),
            ("approve", "failed_before_dispatch"),
            ("reject", "failed_before_dispatch"),
            ("approve", "resolved"),
            ("reject", "resolved"),
        ];
        for (decision, outcome) in cases {
            let card = proto_approval(routed_approval_for_projection(
                Some(decision),
                Some(outcome),
                now + 60_000,
            ));
            assert_eq!(
                card.state,
                ApprovalState::Unavailable as i32,
                "a definitive {outcome} settlement must not report the requested {decision} decision as the state"
            );
            assert_eq!(
                card.decision,
                ApprovalDecision::Unspecified as i32,
                "the native call did not honour the requested {decision} decision ({outcome})"
            );
        }
    }

    #[test]
    fn proto_approval_projects_resolution_without_a_decision_as_unavailable() {
        use whalerein_proto::{ApprovalDecision, ApprovalState};

        let now = crate::util::now_unix_ms();
        let card = proto_approval(routed_approval_for_projection(
            None,
            Some("resolved"),
            now + 60_000,
        ));
        assert_eq!(card.state, ApprovalState::Unavailable as i32);
        assert_eq!(card.decision, ApprovalDecision::Unspecified as i32);
    }
}
