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
    /// True after Host accepts a non-Queue submission until the Host's session
    /// list observes `running == true` (preventing a stale list page from
    /// briefly flashing the row back to `Idle`).
    #[serde(default)]
    pub accepted_pending_host_sync: bool,
}

impl OutboxEntry {
    /// Whether this entry projects a local bubble into the conversation
    /// timeline when its session is open.
    pub(crate) fn projects_timeline_bubble(&self) -> bool {
        if self.queued_behind_turn {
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

    /// Whether this entry was accepted by the Host and is still waiting for the
    /// Host's session list to catch up with `running == true`.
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

    /// All sessions that should currently project `running = true` in the
    /// session list (either actively uploading or freshly accepted before the
    /// Host's session list catches up).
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

    /// Clear `accepted_pending_host_sync` for `session` once the Host's session
    /// list has caught up and reported `running == true`.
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
            entry.accepted_pending_host_sync =
                entry.delivery != AppDeliveryChoice::Queue && !entry.interrupt_after_send;
            Some(entry.clone())
        } else {
            None
        };
        let evicted = self.evict_excess_accepted();
        (updated, evicted)
    }

    /// Mark an entry as `Uncertain`.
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

    /// Mark any in-flight entries for `session` as already stopped when a
    /// manual stop RPC is dispatched directly, preventing a late send receipt
    /// from dispatching a duplicate interrupt.
    pub(crate) fn mark_stop_dispatched_for_session(&mut self, session: &SessionRef) {
        for entry in &mut self.entries {
            if &entry.session == session && matches!(entry.state, OutboxState::Sending) {
                entry.interrupt_after_send = false;
                entry.stop_dispatched = true;
            }
        }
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

    /// Reconcile `Accepted` entries for `session` against one committed
    /// timeline item from a live event.
    pub(crate) fn retire_committed_by_item(
        &mut self,
        session: &SessionRef,
        item: &crate::app_state::snapshot::TimelineItem,
    ) -> Vec<OutboxEntry> {
        if item.role != crate::app_state::snapshot::ItemRole::User {
            return Vec::new();
        }
        let item_text = crate::app_state::timeline::text_of(item).unwrap_or_default();
        let has_attachment = item.blocks.iter().any(|block| {
            matches!(
                block.payload,
                crate::app_state::snapshot::BlockPayload::Attachment { .. }
            )
        });
        let mut retired = Vec::new();
        let mut keep = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            let matches_item = &entry.session == session
                && matches!(entry.state, OutboxState::Accepted { .. })
                && match &entry.state {
                    OutboxState::Accepted {
                        message_id: Some(mid),
                        ..
                    } if !mid.is_empty() && mid == &item.item_id => true,
                    _ if !entry.text.trim().is_empty() => item_text.trim() == entry.text.trim(),
                    _ => item_text.trim().is_empty() && has_attachment,
                };
            if matches_item {
                retired.push(entry);
            } else {
                keep.push(entry);
            }
        }
        self.entries = keep;
        retired
    }

    /// Reconcile `Accepted` entries for `session` against committed user
    /// messages (from history or live events). Matching entries are retired and
    /// returned so the controller can delete their SQLite rows (staging files
    /// are either seeded into attachment cache or cleaned up).
    pub(crate) fn retire_committed_for_session(
        &mut self,
        session: &SessionRef,
        messages: &[ConversationMessage],
    ) -> Vec<OutboxEntry> {
        if messages.is_empty() {
            return Vec::new();
        }
        let mut retired = Vec::new();
        let mut keep = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if &entry.session == session
                && matches!(entry.state, OutboxState::Accepted { .. })
                && entry_matches_messages(&entry, messages)
            {
                retired.push(entry);
            } else {
                keep.push(entry);
            }
        }
        self.entries = keep;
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

fn entry_matches_messages(entry: &OutboxEntry, messages: &[ConversationMessage]) -> bool {
    let accepted_message_id = match &entry.state {
        OutboxState::Accepted { message_id, .. } => message_id.as_deref(),
        _ => None,
    };
    messages.iter().any(|message| {
        if message.role != crate::conversation::MessageRole::User {
            return false;
        }
        if let Some(expected_id) = accepted_message_id {
            if !expected_id.is_empty() && message.message_id == expected_id {
                return true;
            }
        }
        let text =
            crate::app_state::stores::conversation::message_text_block(message).unwrap_or_default();
        if !entry.text.trim().is_empty() {
            text.trim() == entry.text.trim()
        } else {
            // Attachment-only submission: match any committed user message with
            // at least one attachment block and no conflicting text.
            text.trim().is_empty()
                && message.blocks.iter().any(|block| {
                    matches!(
                        block.content,
                        Some(crate::conversation::content_block::Content::Attachment(_))
                    )
                })
        }
    })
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
        }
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
