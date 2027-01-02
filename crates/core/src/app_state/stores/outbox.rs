//! Session-scoped durable outbox for in-flight, accepted, uncertain and failed
//! message submissions.
//!
//! Submissions belong to a [`SessionRef`], not to the currently mounted
//! conversation viewport. Closing or switching away from a conversation never
//! drops an in-flight upload or a failed retryable bubble; reopening the
//! session hydrates its outbox entries back into [`ConversationStore`], and
//! `Shared::mutate` projects active outbox sends into `SessionListStore` and
//! `ActivityTracker` so session status never disappears on exit.

use serde::{Deserialize, Serialize};

use crate::app_state::backend::SendAttachments;
use crate::app_state::error::{AppError, ErrorCode};
use crate::app_state::snapshot::{
    AppCommandStatus, AppDeliveryChoice, AppDraftLocalUpload, ItemState, SessionRef,
};
use crate::conversation::ConversationMessage;

/// Maximum number of retained `Accepted` entries waiting for committed-message
/// reconciliation across all sessions. Bounds disk and memory if a user sends
/// in a session and never reopens it.
const MAX_ACCEPTED_ENTRIES: usize = 32;

/// Lifecycle of one outbox entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboxState {
    /// Submitted locally; wire upload / RPC is still in flight.
    Sending,
    /// Host accepted or settled the submission; retained until the committed
    /// user message arrives (so local uploads can seed the attachment cache) or
    /// the bounded accepted window evicts it.
    Accepted {
        command_id: Option<String>,
        message_id: Option<String>,
    },
    /// Outcome is ambiguous (for example, the process exited after writing the
    /// durable `SendRecord`, or the Host returned `Uncertain`).
    Uncertain {
        command_id: Option<String>,
        error: Option<AppError>,
    },
    /// Definitive failure; stays visible in the session timeline as a retryable
    /// bubble until the user retries or discards it.
    Failed { error: AppError },
}

/// One durable submission owned by [`OutboxStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub client_id: String,
    pub sequence: u64,
    pub operation_id: String,
    pub session: SessionRef,
    pub text: String,
    pub delivery: AppDeliveryChoice,
    pub attachments: SendAttachments,
    pub created_at_unix_ms: i64,
    pub state: OutboxState,
    /// User tapped Stop while this turn-starting send was still in flight.
    #[serde(default)]
    pub interrupt_after_send: bool,
    /// True once a proof path already dispatched the deferred stop.
    #[serde(default)]
    pub stop_dispatched: bool,
    /// True when submitted as `Queue` behind an already-running turn (no local
    /// transcript bubble).
    #[serde(default)]
    pub queued_behind_turn: bool,
    /// True after Host accepts a non-Queue submission until an authoritative
    /// Host session-list page observes the session (whether it reports the
    /// turn running or finished), preventing a stale pre-acceptance page from
    /// briefly flashing the row back to `Idle`.
    #[serde(default)]
    pub accepted_pending_host_sync: bool,
    /// Committed user message ids already visible in the session timeline when
    /// this submission was created (bounded to the newest window). `None`
    /// means no baseline could be established, including rows persisted by an
    /// older client before this field existed; such an entry only retires on
    /// message/delivery identity, never on text or attachments alone.
    #[serde(default)]
    pub baseline_user_ids: Option<Vec<String>>,
    /// Whether `baseline_user_ids` is the complete set of committed user
    /// messages visible at submission time. It is `false` for a session whose
    /// baseline was windowed: a message outside a truncated baseline may still
    /// be older history, so it can never prove that *this* submission
    /// committed. Retiring on such a guess replaces the user's unsent text (and
    /// deletes its staged files) with an older look-alike message.
    ///
    /// A record written before this field existed keeps the permissive legacy
    /// behavior: an upgrade must not strand an already-failed bubble that the
    /// previous version could still retire.
    #[serde(default = "baseline_complete_for_legacy_entries")]
    pub baseline_complete: bool,
}

/// Legacy rows predate `baseline_complete`; keep their previous behavior.
fn baseline_complete_for_legacy_entries() -> bool {
    true
}

/// One outbox entry retired by a committed-message proof, paired with the
/// committed message id that proved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetiredOutboxEntry {
    pub entry: OutboxEntry,
    pub committed_message_id: String,
}

impl OutboxEntry {
    /// Whether this entry projects a local bubble into the conversation
    /// timeline when its session is open.
    pub(crate) fn projects_timeline_bubble(&self) -> bool {
        // A queue-behind-turn send projects no transient bubble while it is
        // in flight or accepted (the pending queue strip owns it). Once a
        // recovered entry is Failed or Uncertain it is no longer queued behind
        // a turn: it must project a retryable bubble so the failed-send badge
        // has a user-reachable retry/discard affordance.
        if self.queued_behind_turn
            && matches!(
                self.state,
                OutboxState::Sending | OutboxState::Accepted { .. }
            )
        {
            return false;
        }
        match &self.state {
            OutboxState::Sending | OutboxState::Uncertain { .. } | OutboxState::Failed { .. } => {
                true
            }
            OutboxState::Accepted { message_id, .. } => {
                // Once a message_id is known, the committed history/live lane
                // owns the row; without one, keep the pending bubble until the
                // echo arrives.
                self.delivery != AppDeliveryChoice::Queue && message_id.is_none()
            }
        }
    }

    /// Timeline item state corresponding to this outbox entry.
    pub(crate) fn timeline_item_state(&self) -> ItemState {
        match &self.state {
            OutboxState::Sending | OutboxState::Accepted { .. } => ItemState::Pending,
            OutboxState::Uncertain { .. } => ItemState::Uncertain,
            OutboxState::Failed { .. } => ItemState::Failed,
        }
    }

    /// Whether this entry currently represents an active in-flight turn-starting
    /// send that should keep the session's running status alive even after
    /// closing the conversation page.
    pub(crate) fn is_optimistic_running(&self) -> bool {
        self.delivery != AppDeliveryChoice::Queue
            && !self.interrupt_after_send
            && matches!(self.state, OutboxState::Sending)
    }

    /// Whether this entry was accepted by the Host and is still waiting for an
    /// authoritative Host session-list page to observe its session.
    pub(crate) fn is_accepted_pending_host_sync(&self) -> bool {
        self.delivery != AppDeliveryChoice::Queue
            && !self.interrupt_after_send
            && matches!(self.state, OutboxState::Accepted { .. })
            && self.accepted_pending_host_sync
    }

    /// Whether this entry represents a failed or uncertain send that should
    /// surface a failed-send badge in the session list.
    pub(crate) fn is_failed_or_uncertain(&self) -> bool {
        matches!(
            self.state,
            OutboxState::Failed { .. } | OutboxState::Uncertain { .. }
        )
    }

    /// Command status projected when this entry is the newest submission.
    pub(crate) fn command_status(&self) -> AppCommandStatus {
        match &self.state {
            OutboxState::Sending => AppCommandStatus::Submitted,
            OutboxState::Accepted { .. } => AppCommandStatus::Accepted,
            OutboxState::Uncertain { .. } => AppCommandStatus::Uncertain,
            OutboxState::Failed { .. } => AppCommandStatus::Rejected,
        }
    }
}

/// Session-keyed outbox store. Survives `close_conversation` and
/// `open_conversation`; cleared only on `reset_identity` or host removal.
#[derive(Default)]
pub(crate) struct OutboxStore {
    entries: Vec<OutboxEntry>,
    /// Next monotonic counter for client IDs, kept above any hydrated entry.
    next_sequence: u64,
}

impl OutboxStore {
    pub(crate) fn max_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Insert or replace one entry by `client_id`.
    pub(crate) fn upsert(&mut self, entry: OutboxEntry) {
        self.next_sequence = self.next_sequence.max(entry.sequence);
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| item.client_id == entry.client_id)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Remove and return an entry by `client_id`.
    pub(crate) fn remove(&mut self, client_id: &str) -> Option<OutboxEntry> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.client_id == client_id)?;
        Some(self.entries.remove(index))
    }

    /// Lookup an entry by `client_id`.
    #[cfg(test)]
    pub(crate) fn get(&self, client_id: &str) -> Option<&OutboxEntry> {
        self.entries
            .iter()
            .find(|entry| entry.client_id == client_id)
    }

    /// All entries belonging to `session`, in creation/sequence order.
    pub(crate) fn entries_for_session(&self, session: &SessionRef) -> Vec<OutboxEntry> {
        self.entries
            .iter()
            .filter(|entry| &entry.session == session)
            .cloned()
            .collect()
    }

    /// Clone one entry by `client_id` for persistence after a mutation.
    pub(crate) fn entry_clone(&self, client_id: &str) -> Option<OutboxEntry> {
        self.entries
            .iter()
            .find(|entry| entry.client_id == client_id)
            .cloned()
    }

    /// All sessions that should currently project `running = true` in the
    /// session list (either actively uploading or freshly accepted before an
    /// authoritative Host list page observes the session).
    pub(crate) fn running_sessions(&self) -> Vec<SessionRef> {
        let mut sessions = Vec::new();
        for entry in &self.entries {
            if (entry.is_optimistic_running() || entry.is_accepted_pending_host_sync())
                && !sessions.contains(&entry.session)
            {
                sessions.push(entry.session.clone());
            }
        }
        sessions
    }

    /// Clear `accepted_pending_host_sync` for `session` once an authoritative
    /// Host session-list page has observed it. The Host's `running` value on
    /// that page is authoritative: a fast turn that already finished, or a
    /// cold-start page that never saw `running == true`, must not stay pinned
    /// locally as Running.
    pub(crate) fn clear_accepted_host_sync(&mut self, session: &SessionRef) {
        for entry in &mut self.entries {
            if &entry.session == session && entry.accepted_pending_host_sync {
                entry.accepted_pending_host_sync = false;
            }
        }
    }

    /// All sessions that currently have at least one failed or uncertain send.
    pub(crate) fn failed_sessions(&self) -> Vec<SessionRef> {
        let mut sessions = Vec::new();
        for entry in &self.entries {
            if entry.is_failed_or_uncertain() && !sessions.contains(&entry.session) {
                sessions.push(entry.session.clone());
            }
        }
        sessions
    }

    /// Whether `session` has an in-flight turn-starting send.
    pub(crate) fn has_running_send(&self, session: &SessionRef) -> bool {
        self.entries
            .iter()
            .any(|entry| &entry.session == session && entry.is_optimistic_running())
    }

    /// Reconcile an outbox entry when send recovery proves or rejects its
    /// `operation_id`. Returns `(updated_to_persist, removed_entry)`.
    pub(crate) fn reconcile_recovery_by_operation(
        &mut self,
        operation_id: &str,
        proved: bool,
        rejected: bool,
    ) -> (Option<OutboxEntry>, Option<OutboxEntry>) {
        if operation_id.is_empty() {
            return (None, None);
        }
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.operation_id == operation_id)
        else {
            return (None, None);
        };
        if proved {
            return (None, Some(self.entries.remove(index)));
        }
        if rejected {
            let entry = &mut self.entries[index];
            entry.state = OutboxState::Failed {
                error: AppError::new(ErrorCode::HostRejected),
            };
            entry.interrupt_after_send = false;
            return (Some(entry.clone()), None);
        }
        (None, None)
    }

    /// Clear `local_uploads` from an accepted entry once its staging files have
    /// already been deleted (e.g. cacheless CLI/test environments).
    pub(crate) fn clear_local_uploads(&mut self, client_id: &str) -> Option<OutboxEntry> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.client_id == client_id)?;
        entry.attachments.local_uploads.clear();
        Some(entry.clone())
    }

    /// Mark an entry as `Accepted` and evict excess oldest `Accepted` entries,
    /// returning `(updated_entry, evicted_entries)` so callers can persist the
    /// update and delete evicted rows + staging files.
    pub(crate) fn mark_accepted(
        &mut self,
        client_id: &str,
        command_id: Option<String>,
        message_id: Option<String>,
    ) -> (Option<OutboxEntry>, Vec<OutboxEntry>) {
        let updated = if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.client_id == client_id)
        {
            entry.state = OutboxState::Accepted {
                command_id,
                message_id,
            };
            // A submission whose deferred stop was already consumed by its
            // proof (or dispatched directly) is not held running locally; the
            // authoritative Host list decides its row status.
            entry.accepted_pending_host_sync = entry.delivery != AppDeliveryChoice::Queue
                && !entry.interrupt_after_send
                && !entry.stop_dispatched;
            Some(entry.clone())
        } else {
            None
        };
        let evicted = self.evict_excess_accepted();
        (updated, evicted)
    }

    /// Mark an entry as `Uncertain`.
    ///
    /// Unlike a terminal failure, an uncertain outcome keeps any already-armed
    /// deferred stop: if a late or recovered accepted proof lands, that
    /// pre-timeout Stop must still be claimable once.
    pub(crate) fn mark_uncertain(
        &mut self,
        client_id: &str,
        command_id: Option<String>,
        error: Option<AppError>,
    ) -> Option<OutboxEntry> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.client_id == client_id)?;
        entry.state = OutboxState::Uncertain { command_id, error };
        Some(entry.clone())
    }

    /// Mark an entry as `Failed` and clear any armed deferred stop.
    pub(crate) fn mark_failed(&mut self, client_id: &str, error: AppError) -> Option<OutboxEntry> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.client_id == client_id)?;
        entry.state = OutboxState::Failed { error };
        entry.interrupt_after_send = false;
        Some(entry.clone())
    }

    /// Arm a deferred stop on the newest in-flight turn-starting send for
    /// `session`, returning the updated entry if armed.
    pub(crate) fn arm_interrupt(&mut self, session: &SessionRef) -> Option<OutboxEntry> {
        let entry = self.entries.iter_mut().rev().find(|entry| {
            &entry.session == session
                && entry.delivery != AppDeliveryChoice::Queue
                && matches!(entry.state, OutboxState::Sending)
                && !entry.stop_dispatched
        })?;
        entry.interrupt_after_send = true;
        Some(entry.clone())
    }

    /// Mark any in-flight or outcome-unknown entries for `session` as already
    /// stopped when a manual stop RPC is dispatched directly, preventing a
    /// late or recovered send receipt from dispatching a duplicate interrupt.
    /// An `Uncertain` entry may still carry an armed pre-timeout stop and can
    /// still receive a late accepted receipt, so the direct stop must consume
    /// that arming exactly like it does for a `Sending` entry.
    ///
    /// Returns the entries whose durable state changed so the caller persists
    /// the consumed arming; a stale armed row reloaded after a restart could
    /// otherwise replay the stop when a late accepted proof lands.
    pub(crate) fn mark_stop_dispatched_for_session(
        &mut self,
        session: &SessionRef,
    ) -> Vec<OutboxEntry> {
        let mut changed = Vec::new();
        for entry in &mut self.entries {
            if &entry.session == session
                && matches!(
                    entry.state,
                    OutboxState::Sending | OutboxState::Uncertain { .. }
                )
                && (entry.interrupt_after_send || !entry.stop_dispatched)
            {
                entry.interrupt_after_send = false;
                entry.stop_dispatched = true;
                changed.push(entry.clone());
            }
        }
        changed
    }

    /// Claim and consume an armed deferred stop on `client_id` once its send
    /// proof has landed. Returns `true` at most once per entry.
    pub(crate) fn claim_interrupt(&mut self, client_id: &str) -> bool {
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.client_id == client_id)
        else {
            return false;
        };
        if entry.interrupt_after_send && !entry.stop_dispatched {
            entry.stop_dispatched = true;
            entry.interrupt_after_send = false;
            true
        } else {
            false
        }
    }

    /// Whether any retained outbox entry still references `staging_path`.
    pub(crate) fn references_staging_path(&self, staging_path: &str) -> bool {
        if staging_path.trim().is_empty() {
            return false;
        }
        self.entries.iter().any(|entry| {
            entry.attachments.local_uploads.iter().any(|upload| {
                upload.staging_path == staging_path
                    || upload.thumbnail_path.as_deref() == Some(staging_path)
            })
        })
    }

    /// Reconcile outbox entries for `session` against one committed user
    /// message from a live event. A live commit is direct proof that one
    /// pending submission of that content/identity landed, whatever its prior
    /// local state (`Sending`, `Accepted`, `Failed`, or `Uncertain`).
    pub(crate) fn retire_committed_for_message(
        &mut self,
        session: &SessionRef,
        message: &ConversationMessage,
    ) -> Vec<RetiredOutboxEntry> {
        self.retire_matching(session, std::slice::from_ref(message), false)
    }

    /// Reconcile outbox entries for `session` against committed user messages
    /// from a history/cache baseline. Matching entries are retired and returned
    /// so the controller can reconcile the conversation and release or seed
    /// their staging uploads.
    ///
    /// Unlike a live commit, a baseline can contain older messages. Content
    /// matching therefore requires proof that the message is new relative to
    /// the submission: it must not be one of the committed ids already visible
    /// when the entry was created, and when the Host supplies a trustworthy
    /// authored timestamp it must not predate the submission.
    pub(crate) fn retire_committed_for_session(
        &mut self,
        session: &SessionRef,
        messages: &[ConversationMessage],
    ) -> Vec<RetiredOutboxEntry> {
        self.retire_matching(session, messages, true)
    }

    fn retire_matching(
        &mut self,
        session: &SessionRef,
        messages: &[ConversationMessage],
        require_newness: bool,
    ) -> Vec<RetiredOutboxEntry> {
        if messages.is_empty() {
            return Vec::new();
        }
        let mut remaining: Vec<OutboxEntry> = std::mem::take(&mut self.entries);
        let mut retired = Vec::new();
        for message in messages {
            if message.role != crate::conversation::MessageRole::User {
                continue;
            }
            // Identity wins over content: a Host-assigned message id or a
            // delivery/operation correlation proves the exact submission.
            let mut chosen = remaining.iter().enumerate().position(|(_, entry)| {
                &entry.session == session && entry_identity_matches_message(entry, message)
            });
            if chosen.is_none() {
                // Content proof, oldest submission first, at most one entry
                // per committed message so one echo cannot retire two sends.
                chosen = remaining.iter().enumerate().position(|(_, entry)| {
                    &entry.session == session
                        && entry_content_matches_message(entry, message)
                        && (!require_newness || message_is_new_for_entry(entry, message))
                });
            }
            if let Some(index) = chosen {
                let entry = remaining.remove(index);
                retired.push(RetiredOutboxEntry {
                    entry,
                    committed_message_id: message.message_id.clone(),
                });
            }
        }
        self.entries = remaining;
        retired
    }

    /// Hydrate entries loaded from SQLite on cold start.
    ///
    /// Entries that were `Sending` when a previous process terminated cannot
    /// still be on the wire: those with a durable `SendRecord` become
    /// `Uncertain` so recovery can check them without duplicating, and the rest
    /// become `Failed` so the user can retry with one tap. Missing staging
    /// files are stripped; entries that become completely empty are dropped.
    ///
    /// Returns `(changed_entries_to_persist, dropped_client_ids)`.
    pub(crate) fn hydrate_from_disk(
        &mut self,
        loaded: Vec<OutboxEntry>,
        has_send_record: impl Fn(&str) -> bool,
    ) -> (Vec<OutboxEntry>, Vec<String>) {
        let mut to_persist = Vec::new();
        let mut to_delete = Vec::new();
        for mut entry in loaded {
            if self
                .entries
                .iter()
                .any(|existing| existing.client_id == entry.client_id)
            {
                continue;
            }
            let mut changed = false;
            let original_uploads = entry.attachments.local_uploads.len();
            entry
                .attachments
                .local_uploads
                .retain(|upload| std::path::Path::new(&upload.staging_path).is_file());
            if entry.attachments.local_uploads.len() != original_uploads {
                changed = true;
            }
            let is_empty = entry.text.trim().is_empty() && entry.attachments.is_empty();
            if is_empty {
                to_delete.push(entry.client_id);
                continue;
            }
            if matches!(entry.state, OutboxState::Sending) {
                entry.state = if has_send_record(&entry.operation_id) {
                    OutboxState::Uncertain {
                        command_id: None,
                        error: None,
                    }
                } else {
                    OutboxState::Failed {
                        error: AppError::new(ErrorCode::Unavailable),
                    }
                };
                entry.interrupt_after_send = false;
                // The process that queued this send behind a turn is gone; a
                // recovered failure/uncertainty is no longer waiting in that
                // turn's queue and must surface as a recoverable bubble.
                entry.queued_behind_turn = false;
                changed = true;
            }
            if matches!(entry.state, OutboxState::Accepted { .. }) && entry.interrupt_after_send {
                // Accepted already proved the send and its original receipt
                // path consumed any deferred stop. Older clients persisted the
                // pre-claim clone here; never let hydration replay the stop.
                entry.interrupt_after_send = false;
                entry.stop_dispatched = true;
                changed = true;
            }
            self.next_sequence = self.next_sequence.max(entry.sequence);
            if changed {
                to_persist.push(entry.clone());
            }
            self.entries.push(entry);
        }
        (to_persist, to_delete)
    }

    /// Collect all local uploads belonging to entries of `removed_hosts`,
    /// removing those entries from memory.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) -> Vec<AppDraftLocalUpload> {
        if removed_hosts.is_empty() {
            return Vec::new();
        }
        let mut dropped = Vec::new();
        self.entries.retain(|entry| {
            if removed_hosts.contains(&entry.session.host_id) {
                dropped.extend(entry.attachments.local_uploads.iter().cloned());
                false
            } else {
                true
            }
        });
        dropped
    }

    /// Reset all outbox state for an identity reset.
    pub(crate) fn reset_identity(&mut self) -> Vec<AppDraftLocalUpload> {
        let dropped = self
            .entries
            .iter()
            .flat_map(|entry| entry.attachments.local_uploads.iter().cloned())
            .collect();
        self.entries.clear();
        self.next_sequence = 0;
        dropped
    }

    fn evict_excess_accepted(&mut self) -> Vec<OutboxEntry> {
        let accepted_count = self
            .entries
            .iter()
            .filter(|entry| matches!(entry.state, OutboxState::Accepted { .. }))
            .count();
        if accepted_count <= MAX_ACCEPTED_ENTRIES {
            return Vec::new();
        }
        let mut to_evict = accepted_count - MAX_ACCEPTED_ENTRIES;
        let mut evicted = Vec::with_capacity(to_evict);
        let mut keep = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if to_evict > 0 && matches!(entry.state, OutboxState::Accepted { .. }) {
                evicted.push(entry);
                to_evict -= 1;
            } else {
                keep.push(entry);
            }
        }
        self.entries = keep;
        evicted
    }
}

/// Timestamp floor below which a Host `authored_at_unix_ms` is treated as
/// unavailable (adapters commonly emit `0`) rather than as a real epoch.
const AUTHORED_EPOCH_FLOOR_MS: i64 = 1_000_000_000_000;
/// Bounded clock skew tolerated between the client submission clock and the
/// Host authored timestamp of the committed message.
const AUTHORED_SKEW_MS: i64 = 300_000;

/// Identity proof for one submission: a Host-assigned committed message id
/// matching the accepted receipt, or a delivery id correlating the operation.
fn entry_identity_matches_message(entry: &OutboxEntry, message: &ConversationMessage) -> bool {
    if message.role != crate::conversation::MessageRole::User {
        return false;
    }
    let delivery = message.delivery_id.as_deref().filter(|id| !id.is_empty());
    if delivery.is_some_and(|id| id == entry.client_id || id == entry.operation_id) {
        return true;
    }
    if let OutboxState::Accepted {
        message_id: Some(mid),
        ..
    } = &entry.state
    {
        if !mid.is_empty() && message.message_id == *mid {
            return true;
        }
    }
    false
}

/// Content proof (text or attachment shape). An accepted entry with a known
/// Host message id is identity-only: a later message that merely repeats the
/// same text or carries an attachment is not proof for that submission.
fn entry_content_matches_message(entry: &OutboxEntry, message: &ConversationMessage) -> bool {
    if message.role != crate::conversation::MessageRole::User {
        return false;
    }
    if let OutboxState::Accepted {
        message_id: Some(mid),
        ..
    } = &entry.state
    {
        if !mid.is_empty() {
            return false;
        }
    }
    let committed_text =
        crate::app_state::stores::conversation::message_text_block(message).unwrap_or_default();
    let entry_text = entry.text.trim();
    if !entry_text.is_empty() {
        committed_text.trim() == entry_text
    } else {
        committed_text.trim().is_empty() && attachment_shape_matches(entry, message)
    }
}

/// Whether a committed baseline message is new relative to the submission.
/// A message id already visible when the entry was created is older history
/// and can never prove this send committed.
fn message_is_new_for_entry(entry: &OutboxEntry, message: &ConversationMessage) -> bool {
    let authored = message.authored_at_unix_ms;
    let authored_is_epoch = authored >= AUTHORED_EPOCH_FLOOR_MS;
    match &entry.baseline_user_ids {
        Some(baseline) => {
            if baseline.iter().any(|id| id == &message.message_id) {
                return false;
            }
            if !entry.baseline_complete {
                // A windowed baseline cannot prove newness for a message it no
                // longer names; only a trustworthy timestamp can.
                return authored_is_epoch
                    && entry.created_at_unix_ms > 0
                    && authored.saturating_add(AUTHORED_SKEW_MS) >= entry.created_at_unix_ms;
            }
            if authored_is_epoch
                && entry.created_at_unix_ms > 0
                && authored.saturating_add(AUTHORED_SKEW_MS) < entry.created_at_unix_ms
            {
                return false;
            }
            true
        }
        // Legacy/unknown baseline: content alone is not enough unless the
        // commit carries a trustworthy timestamp after the submission.
        None => {
            authored_is_epoch
                && (entry.created_at_unix_ms <= 0
                    || authored.saturating_add(AUTHORED_SKEW_MS) >= entry.created_at_unix_ms)
        }
    }
}

fn attachment_shape_matches(entry: &OutboxEntry, message: &ConversationMessage) -> bool {
    let committed: Vec<(String, String)> = message
        .blocks
        .iter()
        .filter_map(|block| match block.content.as_ref()? {
            crate::conversation::content_block::Content::Attachment(attachment) => {
                Some((attachment.name.clone(), attachment.media_type.clone()))
            }
            _ => None,
        })
        .collect();
    let mut expected: Vec<(String, String, bool)> = Vec::new();
    for upload in &entry.attachments.local_uploads {
        expected.push((upload.name.clone(), upload.media_type.clone(), true));
    }
    for remote in &entry.attachments.remote_refs {
        let media_type = match remote.kind {
            crate::app_state::snapshot::AppRemoteEntryKind::Directory => "inode/directory",
            crate::app_state::snapshot::AppRemoteEntryKind::Image => "image/*",
            crate::app_state::snapshot::AppRemoteEntryKind::File => "application/octet-stream",
        };
        let name = if !remote.display_path.trim().is_empty() {
            remote.display_path.clone()
        } else {
            remote.full_path.clone()
        };
        expected.push((name, media_type.to_owned(), false));
    }
    if expected.is_empty() || expected.len() != committed.len() {
        return false;
    }
    let mut used = vec![false; committed.len()];
    for (name, media_type, is_local) in &expected {
        let Some(position) =
            committed
                .iter()
                .enumerate()
                .position(|(index, (committed_name, committed_media))| {
                    if used[index] {
                        return false;
                    }
                    if *is_local {
                        // Local uploads are proof only when the committed attachment
                        // names the same file with a compatible media type.
                        committed_name == name && media_types_match(media_type, committed_media)
                    } else {
                        committed_name == name || media_types_match(media_type, committed_media)
                    }
                })
        else {
            return false;
        };
        used[position] = true;
    }
    true
}

fn media_types_match(expected: &str, committed: &str) -> bool {
    expected == committed || (expected == "image/*" && committed.starts_with("image/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::snapshot::{AppDraftLocalUploadKind, AppDraftUploadState};

    fn sample_upload(path: &str) -> AppDraftLocalUpload {
        AppDraftLocalUpload {
            id: "u-1".to_owned(),
            name: "Camera-1.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 1024,
            kind: AppDraftLocalUploadKind::Camera,
            staging_path: path.to_owned(),
            thumbnail_path: None,
            upload_state: AppDraftUploadState::Staged,
            error: None,
        }
    }

    fn sample_entry(client_id: &str, session_id: &str, upload_path: Option<&str>) -> OutboxEntry {
        OutboxEntry {
            client_id: client_id.to_owned(),
            sequence: 1,
            operation_id: "0123456789abcdef0123456789abcdef".to_owned(),
            session: SessionRef::new("h1", session_id),
            text: String::new(),
            delivery: AppDeliveryChoice::Send,
            attachments: SendAttachments {
                local_uploads: upload_path.map(sample_upload).into_iter().collect(),
                remote_refs: Vec::new(),
            },
            created_at_unix_ms: 100,
            state: OutboxState::Sending,
            interrupt_after_send: false,
            stop_dispatched: false,
            queued_behind_turn: false,
            accepted_pending_host_sync: false,
            baseline_user_ids: None,
            baseline_complete: false,
        }
    }

    #[test]
    fn a_legacy_row_without_the_baseline_flag_stays_permissive() {
        let entry = sample_entry("client-legacy", "session", None);
        let mut value = serde_json::to_value(&entry).expect("serialize");
        // A row written before `baseline_complete` existed carries no such key.
        value
            .as_object_mut()
            .expect("object")
            .remove("baseline_complete");
        let decoded: OutboxEntry = serde_json::from_value(value).expect("legacy row");
        assert!(
            decoded.baseline_complete,
            "an upgraded client must keep retiring rows its previous version could"
        );
    }

    #[test]
    fn hydrate_converts_in_flight_sending_to_uncertain_or_failed_and_drops_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("camera.jpg");
        std::fs::write(&photo, b"jpg").unwrap();
        let photo_path = photo.to_string_lossy().to_string();

        let mut e1 = sample_entry("local-1", "s1", Some(&photo_path));
        e1.operation_id = "op-on-wire".to_owned();
        let mut e2 = sample_entry("local-2", "s1", Some(&photo_path));
        e2.operation_id = "op-never-sent".to_owned();
        e2.sequence = 2;
        let mut e3 = sample_entry("local-3", "s1", Some("/nonexistent/missing.jpg"));
        e3.sequence = 3;

        let mut store = OutboxStore::default();
        let (to_persist, to_delete) =
            store.hydrate_from_disk(vec![e1, e2, e3], |op| op == "op-on-wire");

        assert_eq!(to_delete, vec!["local-3"]);
        assert_eq!(to_persist.len(), 2);
        assert_eq!(store.max_sequence(), 2);
        assert!(matches!(
            store.get("local-1").unwrap().state,
            OutboxState::Uncertain { .. }
        ));
        assert!(matches!(
            store.get("local-2").unwrap().state,
            OutboxState::Failed { .. }
        ));
        assert!(store.get("local-3").is_none());
    }

    #[test]
    fn running_sessions_tracks_non_queue_sending_entries() {
        let mut store = OutboxStore::default();
        let mut entry = sample_entry("local-1", "s1", None);
        entry.text = "hi".to_owned();
        store.upsert(entry);
        assert!(store.has_running_send(&SessionRef::new("h1", "s1")));

        store.mark_failed("local-1", AppError::new(ErrorCode::Timeout));
        assert!(!store.has_running_send(&SessionRef::new("h1", "s1")));
    }

    #[test]
    fn deferred_interrupt_claims_at_most_once() {
        let mut store = OutboxStore::default();
        let mut entry = sample_entry("local-1", "s1", None);
        entry.text = "hi".to_owned();
        store.upsert(entry);
        assert!(store.arm_interrupt(&SessionRef::new("h1", "s1")).is_some());
        assert!(store.claim_interrupt("local-1"));
        assert!(!store.claim_interrupt("local-1"));
    }
}
