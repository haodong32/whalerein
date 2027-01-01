//! Attachment store: verified downloads and native export outcomes.

use std::collections::HashMap;

use crate::api::DownloadOutcome;

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppAttachmentDescriptor, AppExportOutcome, AttachmentResult, AttachmentTransfer,
    AttachmentsSnapshot, SessionRef, TransferDirection, TransferOrigin, TransferState,
};

/// One verified attachment copy Core holds in its own recoverable cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedAttachmentCopy {
    pub local_path: String,
    pub media_type: String,
    pub ext: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Stable identity of one attachment content inside a session.
pub(crate) type StableAttachmentKey = (SessionRef, String);

/// Maximum number of attachment downloads Core drives at once.
///
/// It matches the download manager's process-local default so the viewport
/// queue and the transport never disagree about capacity.
pub(crate) const MAX_CONCURRENT_ATTACHMENT_DOWNLOADS: usize = 4;

/// Prefer the Host's stable content key; fall back to the occurrence reference
/// for an old Host that does not send one.
pub(crate) fn stable_attachment_key(cache_key: &str, attachment_ref: &str) -> String {
    if cache_key.is_empty() {
        attachment_ref.to_owned()
    } else {
        cache_key.to_owned()
    }
}

#[derive(Default)]
pub(crate) struct AttachmentStore {
    revision: u64,
    transfers: Vec<AttachmentTransfer>,
    descriptors: Vec<AppAttachmentDescriptor>,
    /// Monotonic identity of the current task for each stable attachment key.
    /// A restarted download gets a new generation so the previous task's late
    /// progress or terminal result cannot mutate it.
    current_generation: HashMap<StableAttachmentKey, u64>,
    next_generation: u64,
    /// Waiting automatic viewport prefetches, oldest first. The last entry is
    /// dispatched next (LIFO), so the content the reader stopped on wins.
    queue: Vec<StableAttachmentKey>,
    /// Downloads this store has dispatched but not yet seen settle.
    running: usize,
    /// Verified local copies by stable key. Hydrated from Core's persistent
    /// cache when a conversation opens and updated after every commit.
    cached: HashMap<StableAttachmentKey, CachedAttachmentCopy>,
    /// Latest occurrence reference seen for a stable key. A queued download
    /// reads it at dispatch time, so it never starts with a stale handle.
    latest_refs: HashMap<StableAttachmentKey, String>,
}

impl AttachmentStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn snapshot(&self) -> AttachmentsSnapshot {
        AttachmentsSnapshot {
            revision: self.revision,
            transfers: self.transfers.clone(),
            descriptors: self.descriptors.clone(),
        }
    }

    fn transfer_key(session: &SessionRef, key: &str) -> StableAttachmentKey {
        (session.clone(), key.to_owned())
    }

    /// The stable content identity of one transfer.
    fn key_of(transfer: &AttachmentTransfer) -> String {
        stable_attachment_key(&transfer.cache_key, &transfer.attachment_ref)
    }

    /// Match a transfer by either its stable key or its occurrence reference.
    ///
    /// Shells address a transfer by the reference they last saw, while the
    /// download pipeline addresses it by the stable content key; both resolve
    /// to the same row.
    fn matches(transfer: &AttachmentTransfer, session: &SessionRef, identity: &str) -> bool {
        &transfer.session == session
            && (Self::key_of(transfer) == identity || transfer.attachment_ref == identity)
    }

    pub(crate) fn get(&self, session: &SessionRef, identity: &str) -> Option<&AttachmentTransfer> {
        self.transfers
            .iter()
            .find(|transfer| Self::matches(transfer, session, identity))
    }

    /// Resolve an occurrence reference or stable key to the canonical key under
    /// which this store and the controller's active download map index it.
    pub(crate) fn canonical_key(&self, session: &SessionRef, identity: &str) -> Option<String> {
        self.get(session, identity).map(Self::key_of)
    }

    fn get_mut(&mut self, session: &SessionRef, identity: &str) -> Option<&mut AttachmentTransfer> {
        self.transfers
            .iter_mut()
            .find(|transfer| Self::matches(transfer, session, identity))
    }

    /// Drop every identity-scoped transfer and descriptor while keeping the
    /// generation counter monotonic so cancelled tasks stay fenced.
    pub(crate) fn reset_identity(&mut self) {
        self.transfers.clear();
        self.descriptors.clear();
        self.current_generation.clear();
        self.queue.clear();
        // Dispatch slots are not reset here: an in-flight task owns its slot and
        // releases it exactly once when it settles. Zeroing the counter behind
        // its back would let the settle release another task's slot, raising the
        // effective concurrency above the budget.
        self.cached.clear();
        self.latest_refs.clear();
        self.bump();
    }

    /// Drop transfers, descriptors and task fences for Hosts removed by a Cloud
    /// account change while leaving locally paired Hosts untouched.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        if removed_hosts.is_empty() {
            return;
        }
        let removed =
            |session: &SessionRef| removed_hosts.iter().any(|host| host == &session.host_id);
        let transfers_before = self.transfers.len();
        let descriptors_before = self.descriptors.len();
        let generations_before = self.current_generation.len();
        let cached_before = self.cached.len();
        // Dispatch slots of tasks belonging to a removed Host are released by
        // those tasks when they settle (they are cancelled and their `downloads`
        // entry is dropped), never here: subtracting them would double-release
        // and let the next pump exceed the concurrency budget.
        self.transfers
            .retain(|transfer| !removed(&transfer.session));
        self.descriptors
            .retain(|descriptor| !removed(&descriptor.session));
        self.current_generation
            .retain(|(session, _), _| !removed(session));
        self.queue.retain(|(session, _)| !removed(session));
        self.cached.retain(|(session, _), _| !removed(session));
        self.latest_refs.retain(|(session, _), _| !removed(session));
        if self.transfers.len() != transfers_before
            || self.descriptors.len() != descriptors_before
            || self.current_generation.len() != generations_before
            || self.cached.len() != cached_before
        {
            self.bump();
        }
    }

    /// Insert a queued download unless the same stable key is already queued or
    /// running.
    ///
    /// A completed or failed transfer may be restarted; a queued or running one
    /// is never duplicated. The returned generation fences late updates from a
    /// previous task for the same scoped reference.
    pub(crate) fn begin_download(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        name: &str,
        media_type: &str,
    ) -> Option<u64> {
        self.begin_cached_download(
            session,
            attachment_ref,
            attachment_ref,
            name,
            media_type,
            TransferOrigin::Manual,
        )
    }

    /// Insert a download for one stable content key.
    ///
    /// `attachment_ref` is the freshest occurrence reference the caller holds;
    /// it replaces an older one so a retry never reuses a stale handle. An
    /// existing active transfer is reused and only its reference is refreshed.
    pub(crate) fn begin_cached_download(
        &mut self,
        session: &SessionRef,
        key: &str,
        attachment_ref: &str,
        name: &str,
        media_type: &str,
        origin: TransferOrigin,
    ) -> Option<u64> {
        self.remember_ref(session, key, attachment_ref);
        if self.cached_copy(session, key).is_some() {
            return None;
        }
        // A `Completed`+verified transfer row is only history: the local copy
        // may since have been LRU-evicted or reclaimed by the OS. The
        // `cached_copy` hit above is the authoritative "file still owned"
        // check; without it, eviction left retry/auto-ensure a permanent
        // no-op until relaunch.
        if let Some(transfer) = self.get_mut(session, key) {
            match transfer.state {
                TransferState::Queued | TransferState::Running => {
                    // Keep the newest handle and let an explicit request adopt
                    // a queued prefetch so leaving the viewport will not cancel
                    // what the user asked for. A plain duplicate start is a
                    // no-op and must not publish a new revision.
                    let reference_changed = transfer.attachment_ref != attachment_ref;
                    if reference_changed {
                        transfer.attachment_ref = attachment_ref.to_owned();
                    }
                    let origin_upgraded = origin == TransferOrigin::Manual
                        && transfer.origin != TransferOrigin::Manual;
                    if origin_upgraded {
                        transfer.origin = TransferOrigin::Manual;
                    }
                    if reference_changed || origin_upgraded {
                        self.bump();
                    }
                    return None;
                }
                TransferState::NeedsManualDownload => {
                    if origin == TransferOrigin::Manual {
                        // The placeholder carries the handle from the request
                        // that produced the capsule; a later tap must retire it
                        // in favour of the freshest one.
                        transfer.attachment_ref = attachment_ref.to_owned();
                        return self.promote_manual_download(session, key);
                    }
                    return None;
                }
                _ => {}
            }
        }
        self.next_generation += 1;
        let generation = self.next_generation;
        self.transfers
            .retain(|transfer| !Self::matches(transfer, session, key));
        self.current_generation
            .insert(Self::transfer_key(session, key), generation);
        self.transfers.push(AttachmentTransfer {
            attachment_ref: attachment_ref.to_owned(),
            cache_key: if key == attachment_ref {
                String::new()
            } else {
                key.to_owned()
            },
            origin,
            session: session.clone(),
            direction: TransferDirection::Download,
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            state: TransferState::Queued,
            received: 0,
            total: 0,
            local_path: None,
            verified: false,
            result: None,
            error: None,
            export: None,
            generation,
        });
        self.bump();
        Some(generation)
    }

    /// Record that the automatic policy declined to fetch this occurrence.
    pub(crate) fn mark_needs_manual_download(
        &mut self,
        session: &SessionRef,
        key: &str,
        attachment_ref: &str,
        name: &str,
        media_type: &str,
    ) {
        self.remember_ref(session, key, attachment_ref);
        if let Some(transfer) = self.get_mut(session, key) {
            if matches!(
                transfer.state,
                TransferState::Queued | TransferState::Running
            ) {
                return;
            }
            if transfer.state == TransferState::NeedsManualDownload {
                transfer.attachment_ref = attachment_ref.to_owned();
                self.bump();
                return;
            }
        }
        self.transfers
            .retain(|transfer| !Self::matches(transfer, session, key));
        self.transfers.push(AttachmentTransfer {
            attachment_ref: attachment_ref.to_owned(),
            cache_key: if key == attachment_ref {
                String::new()
            } else {
                key.to_owned()
            },
            origin: TransferOrigin::Auto,
            session: session.clone(),
            direction: TransferDirection::Download,
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            state: TransferState::NeedsManualDownload,
            received: 0,
            total: 0,
            local_path: None,
            verified: false,
            result: None,
            error: None,
            export: None,
            generation: 0,
        });
        self.bump();
    }

    /// Turn a manual-download placeholder into a queued transfer.
    pub(crate) fn promote_manual_download(
        &mut self,
        session: &SessionRef,
        key: &str,
    ) -> Option<u64> {
        self.next_generation += 1;
        let generation = self.next_generation;
        let transfer = self.get_mut(session, key)?;
        transfer.state = TransferState::Queued;
        transfer.origin = TransferOrigin::Manual;
        transfer.generation = generation;
        transfer.error = None;
        self.current_generation
            .insert(Self::transfer_key(session, key), generation);
        self.bump();
        Some(generation)
    }

    /// Remember the newest occurrence reference for a stable key.
    pub(crate) fn remember_ref(&mut self, session: &SessionRef, key: &str, attachment_ref: &str) {
        if attachment_ref.is_empty() {
            return;
        }
        let stored = self
            .latest_refs
            .entry(Self::transfer_key(session, key))
            .or_default();
        if stored != attachment_ref {
            *stored = attachment_ref.to_owned();
        }
    }

    /// The freshest occurrence reference seen for a stable key.
    pub(crate) fn latest_ref(&self, session: &SessionRef, key: &str) -> Option<&str> {
        self.latest_refs
            .get(&Self::transfer_key(session, key))
            .map(String::as_str)
    }

    /// Queue one stable key for dispatch. Duplicate queue entries are ignored.
    pub(crate) fn enqueue(&mut self, session: &SessionRef, key: &str) {
        let entry = Self::transfer_key(session, key);
        if !self.queue.iter().any(|queued| queued == &entry) {
            self.queue.push(entry);
        }
    }

    /// Pop the newest queued download when a concurrency slot is free.
    ///
    /// LIFO ordering means a long scroll leaves the images the reader actually
    /// stopped on at the head of the queue instead of the oldest request.
    pub(crate) fn next_dispatch(&mut self) -> Option<StableAttachmentKey> {
        if self.running >= MAX_CONCURRENT_ATTACHMENT_DOWNLOADS {
            return None;
        }
        let entry = self.queue.pop()?;
        self.running += 1;
        // A dispatched download is running: it can no longer be dropped by a
        // viewport event, only cancelled explicitly.
        let (session, key) = entry.clone();
        if let Some(transfer) = self.get_mut(&session, &key) {
            if transfer.state == TransferState::Queued {
                transfer.state = TransferState::Running;
                transfer.received = 0;
            }
        }
        Some(entry)
    }

    /// Number of queued (not yet dispatched) prefetches.
    #[cfg(test)]
    pub(crate) fn queued_count(&self) -> usize {
        self.queue.len()
    }

    /// Number of downloads this store dispatched and has not seen settle.
    #[cfg(test)]
    pub(crate) fn running_count(&self) -> usize {
        self.running
    }

    /// Release one dispatch slot after a started task settles.
    pub(crate) fn release_slot(&mut self) {
        self.running = self.running.saturating_sub(1);
    }

    /// Remove a queued automatic prefetch that scrolled out of the viewport.
    ///
    /// A running transfer is never interrupted, and a manual request is never
    /// dropped: only an automatic request that has not started yet is removed.
    pub(crate) fn cancel_queued_auto(&mut self, session: &SessionRef, key: &str) -> bool {
        let entry = Self::transfer_key(session, key);
        let Some(transfer) = self.get_mut(session, key) else {
            return false;
        };
        if transfer.state != TransferState::Queued || transfer.origin != TransferOrigin::Auto {
            return false;
        }
        self.queue.retain(|queued| queued != &entry);
        self.transfers
            .retain(|transfer| !Self::matches(transfer, session, key));
        self.current_generation.remove(&entry);
        self.bump();
        true
    }

    /// Remember a verified local copy.
    pub(crate) fn remember_cached(
        &mut self,
        session: &SessionRef,
        key: &str,
        copy: CachedAttachmentCopy,
    ) {
        self.cached.insert(Self::transfer_key(session, key), copy);
        self.bump();
    }

    /// Drop a cached copy whose file disappeared or whose bytes are rejected.
    pub(crate) fn forget_cached(&mut self, session: &SessionRef, key: &str) -> bool {
        if self
            .cached
            .remove(&Self::transfer_key(session, key))
            .is_some()
        {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(crate) fn cached_copy(
        &self,
        session: &SessionRef,
        key: &str,
    ) -> Option<&CachedAttachmentCopy> {
        self.cached.get(&Self::transfer_key(session, key))
    }

    /// Every verified local copy, for hydration walks.
    pub(crate) fn cached_copies(&self) -> &HashMap<StableAttachmentKey, CachedAttachmentCopy> {
        &self.cached
    }

    /// Drop verified copies that are no longer in the persistent index.
    ///
    /// Committing a copy can evict least-recently-used rows (and delete their
    /// files). The projection must forget those copies in the same transition;
    /// otherwise a visible block keeps a local path to a file that no longer
    /// exists instead of re-downloading it.
    pub(crate) fn retain_cached(
        &mut self,
        live: &std::collections::HashSet<(SessionRef, String)>,
    ) -> bool {
        let before = self.cached.len();
        self.cached
            .retain(|(session, key), _| live.contains(&(session.clone(), key.clone())));
        if self.cached.len() == before {
            return false;
        }
        self.bump();
        true
    }

    /// Whether `generation` still identifies the current task for the scoped reference.
    pub(crate) fn is_current_generation(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
    ) -> bool {
        self.current_generation
            .get(&Self::transfer_key(session, attachment_ref))
            == Some(&generation)
    }

    pub(crate) fn progress(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        received: u64,
        total: u64,
    ) -> bool {
        if !self.is_current_generation(session, attachment_ref, generation) {
            return false;
        }
        let Some(transfer) = self.get_mut(session, attachment_ref) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed
                | TransferState::Failed
                | TransferState::Cancelled
                | TransferState::NeedsManualDownload
        ) {
            return false;
        }
        transfer.state = TransferState::Running;
        transfer.received = received;
        transfer.total = total;
        self.bump();
        true
    }

    /// Record the committed download result.
    ///
    /// The staging commit is the linearization point: a cancel observed before
    /// the commit aborts without a file, but a completion reported after the
    /// download returned `Ok` means the file exists. Cancel is best-effort
    /// around that point, so a cancelled transfer that the controller confirms
    /// as committed is promoted to `Completed` instead of claiming "Cancelled"
    /// with a file. The cancelled transfer keeps its generation fence; a
    /// restart replaces the generation and still fences the old task out.
    pub(crate) fn complete(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        outcome: &DownloadOutcome,
    ) -> bool {
        let current_generation = self.is_current_generation(session, attachment_ref, generation);
        let Some(transfer) = self.get_mut(session, attachment_ref) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed | TransferState::NeedsManualDownload
        ) {
            return false;
        }
        if !current_generation {
            return false;
        }
        transfer.state = TransferState::Completed;
        transfer.verified = outcome.verified;
        transfer.local_path = Some(outcome.path.to_string_lossy().into_owned());
        transfer.result = Some(AttachmentResult {
            path: outcome.path.to_string_lossy().into_owned(),
            name: outcome.name.clone(),
            bytes: outcome.bytes,
            sha256: outcome.sha256.clone(),
            media_type: outcome.media_type.clone(),
            verified: outcome.verified,
        });
        transfer.error = None;
        if transfer.total > 0 {
            transfer.received = transfer.total;
        }
        self.current_generation
            .remove(&Self::transfer_key(session, attachment_ref));
        self.bump();
        true
    }

    pub(crate) fn fail(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        error: AppError,
    ) -> bool {
        if !self.is_current_generation(session, attachment_ref, generation) {
            return false;
        }
        let Some(transfer) = self.get_mut(session, attachment_ref) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed
                | TransferState::Failed
                | TransferState::Cancelled
                | TransferState::NeedsManualDownload
        ) {
            return false;
        }
        transfer.state = TransferState::Failed;
        transfer.error = Some(error);
        transfer.local_path = None;
        transfer.verified = false;
        self.current_generation
            .remove(&Self::transfer_key(session, attachment_ref));
        self.bump();
        true
    }

    pub(crate) fn cancel(&mut self, session: &SessionRef, attachment_ref: &str) -> bool {
        let Some(key) = self.canonical_key(session, attachment_ref) else {
            return false;
        };
        let Some(transfer) = self.get_mut(session, &key) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed
                | TransferState::Failed
                | TransferState::Cancelled
                | TransferState::NeedsManualDownload
        ) {
            return false;
        }
        transfer.state = TransferState::Cancelled;
        transfer.error = Some(AppError::new(crate::app_state::error::ErrorCode::Cancelled));
        // Drop any queued-but-not-yet-dispatched entry so a later pump cannot
        // launch a download the caller already cancelled.
        self.queue
            .retain(|(queued_session, queued_key)| queued_session != session || queued_key != &key);
        // Keep the generation fence on the cancelled transfer so a commit
        // already in flight for this exact task can still be observed, while a
        // restarted download replaces the generation and fences the old task.
        self.bump();
        true
    }

    /// Cancel only when `generation` still identifies the active transfer.
    pub(crate) fn cancel_generation(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
    ) -> bool {
        if !self.is_current_generation(session, attachment_ref, generation) {
            return false;
        }
        self.cancel(session, attachment_ref)
    }

    pub(crate) fn record_export(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        outcome: AppExportOutcome,
    ) -> bool {
        let Some(transfer) = self.get_mut(session, attachment_ref) else {
            return false;
        };
        if transfer.generation != generation || transfer.state != TransferState::Completed {
            return false;
        }
        transfer.export = Some(outcome);
        self.bump();
        true
    }

    /// Remember one attachment descriptor for later metadata reads.
    ///
    /// A descriptor is display metadata only; the same reference is replaced
    /// so paging through history cannot accumulate duplicates.
    pub(crate) fn remember_descriptor(&mut self, descriptor: AppAttachmentDescriptor) {
        self.descriptors.retain(|existing| {
            existing.session != descriptor.session
                || existing.attachment_ref != descriptor.attachment_ref
        });
        self.descriptors.push(descriptor);
        self.bump();
    }

    pub(crate) fn descriptor(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
    ) -> Option<&AppAttachmentDescriptor> {
        self.descriptors.iter().find(|descriptor| {
            &descriptor.session == session && descriptor.attachment_ref == attachment_ref
        })
    }

    /// Whether a transfer is still able to receive progress.
    pub(crate) fn is_active(&self, session: &SessionRef, attachment_ref: &str) -> bool {
        self.get(session, attachment_ref).is_some_and(|transfer| {
            matches!(
                transfer.state,
                TransferState::Queued | TransferState::Running
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn outcome(path: &str) -> DownloadOutcome {
        DownloadOutcome {
            path: PathBuf::from(path),
            name: "a".into(),
            bytes: 1,
            sha256: "sha".into(),
            media_type: "text/plain".into(),
            verified: true,
        }
    }

    fn session() -> SessionRef {
        SessionRef::new("host", "session")
    }

    #[test]
    fn a_download_moves_through_progress_to_verified() {
        let mut store = AttachmentStore::default();
        let s = session();
        let generation = store
            .begin_download(&s, "ref", "image.png", "image/png")
            .expect("generation");
        assert!(store.is_active(&s, "ref"));
        assert!(store.progress(&s, "ref", generation, 4, 10));
        let transfer = store.get(&s, "ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Running);
        assert_eq!(transfer.received, 4);
        assert!(store.complete(&s, "ref", generation, &outcome("/tmp/image.png")));
        let transfer = store.get(&s, "ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert!(transfer.verified);
        assert_eq!(transfer.local_path.as_deref(), Some("/tmp/image.png"));
        assert!(!store.is_active(&s, "ref"));
    }

    #[test]
    fn duplicate_starts_are_ignored_while_active() {
        let mut store = AttachmentStore::default();
        let s = session();
        store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        let revision = store.revision();
        assert!(store.begin_download(&s, "ref", "a", "text/plain").is_none());
        assert_eq!(store.revision(), revision);
        store.cancel(&s, "ref");
        assert!(store.begin_download(&s, "ref", "a", "text/plain").is_some());
        assert_eq!(
            store.get(&s, "ref").expect("transfer").state,
            TransferState::Queued
        );
    }

    #[test]
    fn terminal_states_ignore_late_progress() {
        let mut store = AttachmentStore::default();
        let s = session();
        let generation = store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        store.fail(&s, "ref", generation, AppError::from_code("timeout"));
        assert!(!store.progress(&s, "ref", generation, 1, 2));
        assert!(store.get(&s, "ref").expect("transfer").error.is_some());
        assert!(!store.cancel(&s, "ref"));
    }

    #[test]
    fn terminal_transfers_ignore_late_completion_and_failure() {
        let mut store = AttachmentStore::default();
        let s = session();
        let failed = store
            .begin_download(&s, "failed", "a", "text/plain")
            .expect("generation");
        assert!(store.fail(&s, "failed", failed, AppError::from_code("timeout")));
        assert!(!store.complete(&s, "failed", failed, &outcome("/tmp/a")));
        assert!(!store.cancel(&s, "failed"));

        let completed = store
            .begin_download(&s, "completed", "a", "text/plain")
            .expect("generation");
        assert!(store.complete(&s, "completed", completed, &outcome("/tmp/a")));
        assert!(!store.fail(&s, "completed", completed, AppError::from_code("timeout")));
        let transfer = store.get(&s, "completed").expect("completed transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert!(transfer.error.is_none());
    }

    #[test]
    fn a_committed_result_after_cancel_finishes_completed() {
        let mut store = AttachmentStore::default();
        let s = session();
        let generation = store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        assert!(store.cancel(&s, "ref"));
        assert_eq!(
            store.get(&s, "ref").expect("transfer").state,
            TransferState::Cancelled
        );

        assert!(!store.complete(
            &s,
            "ref",
            generation.wrapping_add(1),
            &outcome("/tmp/stale")
        ));
        assert!(store.complete(&s, "ref", generation, &outcome("/tmp/a")));
        let transfer = store.get(&s, "ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert!(transfer.verified);
        assert_eq!(transfer.local_path.as_deref(), Some("/tmp/a"));
        assert!(transfer.result.is_some());
        assert!(transfer.error.is_none());

        let revision = store.revision();
        assert!(!store.complete(&s, "ref", generation, &outcome("/tmp/b")));
        assert_eq!(store.revision(), revision);
        assert_eq!(
            store
                .get(&s, "ref")
                .expect("transfer")
                .local_path
                .as_deref(),
            Some("/tmp/a")
        );
    }

    #[test]
    fn a_cancel_without_a_commit_stays_cancelled() {
        let mut store = AttachmentStore::default();
        let s = session();
        let generation = store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        assert!(store.cancel(&s, "ref"));
        assert!(!store.progress(&s, "ref", generation, 1, 2));
        assert!(!store.fail(&s, "ref", generation, AppError::from_code("timeout")));
        let transfer = store.get(&s, "ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Cancelled);
        assert!(transfer.local_path.is_none());
        assert!(transfer.result.is_none());
    }

    #[test]
    fn a_restarted_download_is_not_finished_by_the_previous_task() {
        let mut store = AttachmentStore::default();
        let s = session();
        let old = store
            .begin_download(&s, "ref", "old", "text/plain")
            .expect("old generation");
        assert!(store.cancel(&s, "ref"));
        let new = store
            .begin_download(&s, "ref", "new", "text/plain")
            .expect("new generation");
        assert_ne!(old, new);
        assert!(!store.complete(&s, "ref", old, &outcome("/tmp/old")));
        assert!(!store.progress(&s, "ref", old, 1, 2));
        assert!(!store.fail(&s, "ref", old, AppError::from_code("timeout")));
        assert!(!store.cancel_generation(&s, "ref", old));
        let transfer = store.get(&s, "ref").expect("new transfer");
        assert_eq!(transfer.state, TransferState::Queued);
        assert!(transfer.result.is_none());
        assert!(store.complete(&s, "ref", new, &outcome("/tmp/new")));
    }

    #[test]
    fn cancelling_marks_the_transfer_without_losing_it() {
        let mut store = AttachmentStore::default();
        let s = session();
        store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        assert!(store.cancel(&s, "ref"));
        assert_eq!(
            store.get(&s, "ref").expect("transfer").state,
            TransferState::Cancelled
        );
        assert!(!store.cancel(&s, "ref"));
    }

    #[test]
    fn two_sessions_sharing_the_same_attachment_ref_do_not_collide() {
        let mut store = AttachmentStore::default();
        let s1 = SessionRef::new("host", "session-1");
        let s2 = SessionRef::new("host", "session-2");

        let g1 = store
            .begin_download(&s1, "att-1", "first.png", "image/png")
            .expect("session 1 generation");
        let g2 = store
            .begin_download(&s2, "att-1", "second.png", "image/png")
            .expect("session 2 generation");
        assert_ne!(g1, g2);
        assert_eq!(store.snapshot().transfers.len(), 2);

        assert!(store.progress(&s1, "att-1", g1, 3, 10));
        assert!(store.progress(&s2, "att-1", g2, 7, 20));
        assert_eq!(store.get(&s1, "att-1").expect("s1").received, 3);
        assert_eq!(store.get(&s2, "att-1").expect("s2").received, 7);

        // Cancelling session 1 does not cancel session 2.
        assert!(store.cancel(&s1, "att-1"));
        assert_eq!(
            store.get(&s1, "att-1").expect("s1").state,
            TransferState::Cancelled
        );
        assert_eq!(
            store.get(&s2, "att-1").expect("s2").state,
            TransferState::Running
        );

        // Completing and exporting session 2 succeeds independently.
        assert!(store.complete(&s2, "att-1", g2, &outcome("/tmp/second.png")));
        assert!(store.record_export(&s2, "att-1", g2, AppExportOutcome::Exported));
        assert_eq!(
            store.get(&s2, "att-1").expect("s2").state,
            TransferState::Completed
        );
        assert_eq!(
            store.get(&s2, "att-1").expect("s2").export,
            Some(AppExportOutcome::Exported)
        );
        assert!(store.get(&s1, "att-1").expect("s1").export.is_none());
    }

    #[test]
    fn descriptors_are_replaced_per_scope_and_listed_in_the_snapshot() {
        let mut store = AttachmentStore::default();
        let other = SessionRef::new("host", "other");
        store.remember_descriptor(AppAttachmentDescriptor {
            session: session(),
            attachment_ref: "ref".into(),
            name: "a.png".into(),
            media_type: "image/png".into(),
            size: 4,
            available: true,
        });
        store.remember_descriptor(AppAttachmentDescriptor {
            session: session(),
            attachment_ref: "ref".into(),
            name: "b.png".into(),
            media_type: "image/png".into(),
            size: 8,
            available: true,
        });
        store.remember_descriptor(AppAttachmentDescriptor {
            session: other.clone(),
            attachment_ref: "ref".into(),
            name: "c.png".into(),
            media_type: "image/png".into(),
            size: 1,
            available: false,
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.descriptors.len(), 2);
        assert_eq!(
            store.descriptor(&session(), "ref").expect("scoped").name,
            "b.png"
        );
        assert_eq!(
            store.descriptor(&other, "ref").expect("other").name,
            "c.png"
        );
        assert!(store.descriptor(&session(), "missing").is_none());
    }

    #[test]
    fn export_outcomes_are_recorded_separately() {
        let mut store = AttachmentStore::default();
        let s = session();
        let generation = store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("generation");
        store.complete(&s, "ref", generation, &outcome("/tmp/a"));
        assert!(store.record_export(&s, "ref", generation, AppExportOutcome::Exported));
        assert_eq!(
            store.get(&s, "ref").expect("transfer").export,
            Some(AppExportOutcome::Exported)
        );
        assert!(!store.record_export(&s, "missing", 0, AppExportOutcome::Failed));
        assert!(!store.progress(&s, "missing", 0, 1, 2));
        assert!(!store.complete(&s, "missing", 0, &outcome("/x")));
        assert!(!store.fail(&s, "missing", 0, AppError::from_code("internal_error")));
    }

    #[test]
    fn stale_export_generations_are_ignored() {
        let mut store = AttachmentStore::default();
        let s = session();
        let first = store
            .begin_download(&s, "ref", "a", "text/plain")
            .expect("first generation");
        assert!(store.complete(&s, "ref", first, &outcome("/tmp/a")));
        assert!(store.record_export(&s, "ref", first, AppExportOutcome::Exported));

        let second = store
            .begin_download(&s, "ref", "b", "text/plain")
            .expect("second generation");
        assert_ne!(first, second);
        assert!(!store.record_export(&s, "ref", first, AppExportOutcome::Failed));
        assert!(store.complete(&s, "ref", second, &outcome("/tmp/b")));
        assert!(!store.record_export(&s, "ref", first, AppExportOutcome::Failed));
        assert!(store.record_export(&s, "ref", second, AppExportOutcome::Exported));
        assert_eq!(
            store.get(&s, "ref").expect("transfer").export,
            Some(AppExportOutcome::Exported)
        );
    }

    fn cached(path: &str) -> CachedAttachmentCopy {
        CachedAttachmentCopy {
            local_path: path.into(),
            media_type: "image/png".into(),
            ext: "png".into(),
            bytes: 42,
            sha256: "digest".into(),
        }
    }

    #[test]
    fn a_stable_key_deduplicates_occurrences_and_renews_the_handle() {
        let mut store = AttachmentStore::default();
        let s = session();
        // Two different occurrences of the same content share one key.
        let first = store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-1",
                "image.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .expect("generation");
        assert!(store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-2",
                "image.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .is_none());
        let transfer = store.get(&s, "content-key").expect("transfer");
        assert_eq!(transfer.cache_key, "content-key");
        assert_eq!(
            transfer.attachment_ref, "ref-2",
            "the freshest occurrence handle replaces the stale one"
        );
        // The transfer is also reachable by the old or the new reference.
        assert!(store.get(&s, "ref-2").is_some());
        assert_eq!(store.latest_ref(&s, "content-key"), Some("ref-2"));
        assert!(store.complete(&s, "content-key", first, &outcome("/tmp/a")));
        // A verified copy that is really cached is never re-queued: the cache
        // hit short-circuits. (A Completed transfer row alone is not proof the
        // file still exists; see the eviction-retry test below.)
        store.remember_cached(&s, "content-key", cached("/tmp/a"));
        assert!(store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-3",
                "image.png",
                "image/png",
                TransferOrigin::Manual,
            )
            .is_none());
    }

    #[test]
    fn a_removed_host_leaves_dispatch_slots_to_the_settling_tasks() {
        let mut store = AttachmentStore::default();
        let s = session();
        for index in 0..2 {
            let key = format!("key-{index}");
            store
                .begin_cached_download(
                    &s,
                    &key,
                    &format!("ref-{index}"),
                    "image.png",
                    "image/png",
                    TransferOrigin::Auto,
                )
                .expect("generation");
            store.enqueue(&s, &key);
        }
        assert!(store.next_dispatch().is_some());
        assert!(store.next_dispatch().is_some());
        assert_eq!(store.running_count(), 2);

        store.clear_hosts(&["host".to_owned()]);
        assert_eq!(
            store.running_count(),
            2,
            "a host removal must not retire slots its cancelled tasks still own"
        );

        // Each cancelled task releases exactly one slot when it settles; a
        // second release per task would raise the effective concurrency above
        // the budget.
        store.release_slot();
        store.release_slot();
        assert_eq!(store.running_count(), 0);
    }

    #[test]
    fn an_identity_reset_leaves_dispatch_slots_to_the_settling_tasks() {
        let mut store = AttachmentStore::default();
        let s = session();
        store
            .begin_cached_download(
                &s,
                "key",
                "ref",
                "image.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .expect("generation");
        store.enqueue(&s, "key");
        assert!(store.next_dispatch().is_some());
        assert_eq!(store.running_count(), 1);

        store.reset_identity();
        assert_eq!(
            store.running_count(),
            1,
            "an identity reset must not zero slots the cancelled task still owns"
        );
        store.release_slot();
        assert_eq!(store.running_count(), 0);
    }

    #[test]
    fn the_queue_is_lifo_and_dispatch_is_bounded_by_capacity() {
        let mut store = AttachmentStore::default();
        let s = session();
        for index in 0..(MAX_CONCURRENT_ATTACHMENT_DOWNLOADS + 2) {
            let key = format!("key-{index}");
            store
                .begin_cached_download(
                    &s,
                    &key,
                    &format!("ref-{index}"),
                    "image.png",
                    "image/png",
                    TransferOrigin::Auto,
                )
                .expect("generation");
            store.enqueue(&s, &key);
        }
        // Enqueueing the same key twice does not duplicate the work.
        store.enqueue(&s, "key-0");
        assert_eq!(
            store.queued_count(),
            MAX_CONCURRENT_ATTACHMENT_DOWNLOADS + 2,
            "all distinct keys stay queued"
        );
        let mut dispatched = Vec::new();
        while let Some((_, key)) = store.next_dispatch() {
            dispatched.push(key);
        }
        assert_eq!(dispatched.len(), MAX_CONCURRENT_ATTACHMENT_DOWNLOADS);
        assert_eq!(store.running_count(), MAX_CONCURRENT_ATTACHMENT_DOWNLOADS);
        assert_eq!(
            dispatched.first().map(String::as_str),
            Some(format!("key-{}", MAX_CONCURRENT_ATTACHMENT_DOWNLOADS + 1).as_str()),
            "the newest request wins the first slot"
        );
        // A settled task frees exactly one slot.
        store.release_slot();
        assert_eq!(
            store.running_count(),
            MAX_CONCURRENT_ATTACHMENT_DOWNLOADS - 1
        );
        assert!(store.next_dispatch().is_some());
    }

    #[test]
    fn leaving_the_viewport_cancels_only_a_queued_automatic_request() {
        let mut store = AttachmentStore::default();
        let s = session();
        store
            .begin_cached_download(
                &s,
                "auto-key",
                "ref",
                "image.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .expect("generation");
        store.enqueue(&s, "auto-key");
        assert!(store.cancel_queued_auto(&s, "auto-key"));
        assert!(store.get(&s, "auto-key").is_none());
        assert_eq!(store.queued_count(), 0);

        // A manual request survives the same viewport event.
        store
            .begin_cached_download(
                &s,
                "manual-key",
                "ref",
                "image.png",
                "image/png",
                TransferOrigin::Manual,
            )
            .expect("generation");
        store.enqueue(&s, "manual-key");
        assert!(!store.cancel_queued_auto(&s, "manual-key"));
        assert!(store.get(&s, "manual-key").is_some());

        // A running automatic request is never interrupted.
        store
            .begin_cached_download(
                &s,
                "running-key",
                "ref",
                "image.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .expect("generation");
        store.enqueue(&s, "running-key");
        let (_, key) = store.next_dispatch().expect("dispatch");
        assert_eq!(key, "running-key");
        assert!(!store.cancel_queued_auto(&s, "running-key"));
        assert!(store.get(&s, "running-key").is_some());
    }

    #[test]
    fn a_manual_request_promotes_a_manual_download_placeholder() {
        let mut store = AttachmentStore::default();
        let s = session();
        store.mark_needs_manual_download(&s, "big", "ref", "big.png", "image/png");
        let transfer = store.get(&s, "big").expect("placeholder");
        assert_eq!(transfer.state, TransferState::NeedsManualDownload);
        assert_eq!(transfer.origin, TransferOrigin::Auto);
        // An automatic retry does not start anything.
        assert!(store
            .begin_cached_download(
                &s,
                "big",
                "ref",
                "big.png",
                "image/png",
                TransferOrigin::Auto,
            )
            .is_none());
        assert_eq!(
            store.get(&s, "big").expect("placeholder").state,
            TransferState::NeedsManualDownload
        );
        // An explicit request promotes it to a queued transfer.
        let generation = store
            .begin_cached_download(
                &s,
                "big",
                "ref",
                "big.png",
                "image/png",
                TransferOrigin::Manual,
            )
            .expect("generation");
        let transfer = store.get(&s, "big").expect("transfer");
        assert_eq!(transfer.state, TransferState::Queued);
        assert_eq!(transfer.origin, TransferOrigin::Manual);
        assert!(store.complete(&s, "big", generation, &outcome("/tmp/big.png")));
    }

    #[test]
    fn cached_copies_hydrate_and_clear_with_the_identity() {
        let mut store = AttachmentStore::default();
        let s = session();
        store.remember_cached(&s, "key", cached("/cache/key.png"));
        assert_eq!(
            store
                .cached_copy(&s, "key")
                .map(|copy| copy.local_path.as_str()),
            Some("/cache/key.png")
        );
        assert_eq!(store.cached_copies().len(), 1);
        assert!(store.forget_cached(&s, "key"));
        assert!(!store.forget_cached(&s, "key"));
        store.remember_cached(&s, "key", cached("/cache/key.png"));
        let other = SessionRef::new("host", "other");
        store.remember_cached(&other, "key", cached("/cache/other.png"));
        store.clear_hosts(&["host".to_owned()]);
        assert!(store.cached_copy(&s, "key").is_none());
        assert!(store.cached_copy(&other, "key").is_none());
        store.remember_cached(&s, "key", cached("/cache/key.png"));
        store.reset_identity();
        assert!(store.cached_copies().is_empty());
        assert!(store.latest_ref(&s, "key").is_none());
        assert_eq!(store.queued_count(), 0);
    }

    #[test]
    fn copies_evicted_from_the_persistent_index_are_forgotten() {
        let mut store = AttachmentStore::default();
        let s = session();
        store.remember_cached(&s, "keep", cached("/cache/keep.png"));
        store.remember_cached(&s, "evicted", cached("/cache/evicted.png"));
        let mut live = std::collections::HashSet::new();
        live.insert((s.clone(), "keep".to_owned()));
        let revision = store.revision();
        assert!(store.retain_cached(&live));
        assert!(store.cached_copy(&s, "keep").is_some());
        assert!(store.cached_copy(&s, "evicted").is_none());
        assert!(store.revision() > revision, "forgetting republishes");
        // Idempotent: nothing left to prune.
        assert!(!store.retain_cached(&live));
    }

    #[test]
    fn cancelling_by_occurrence_ref_drops_a_queued_cached_entry() {
        let mut store = AttachmentStore::default();
        let s = session();
        store
            .begin_cached_download(
                &s,
                "stable-key",
                "occ-ref-1",
                "demo.png",
                "image/png",
                TransferOrigin::Manual,
            )
            .expect("generation");
        store.enqueue(&s, "stable-key");
        assert_eq!(store.queued_count(), 1);
        assert_eq!(
            store.canonical_key(&s, "occ-ref-1").as_deref(),
            Some("stable-key")
        );

        assert!(store.cancel(&s, "occ-ref-1"));
        assert_eq!(store.queued_count(), 0);
        assert_eq!(
            store.get(&s, "stable-key").expect("transfer").state,
            TransferState::Cancelled
        );
        assert!(store.next_dispatch().is_none());
    }

    #[test]
    fn evicted_or_purged_verified_copy_can_be_downloaded_again() {
        let mut store = AttachmentStore::default();
        let s = session();
        let first = store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-1",
                "a.jpg",
                "image/jpeg",
                TransferOrigin::Auto,
            )
            .expect("first generation");
        assert!(store.complete(&s, "content-key", first, &outcome("/cache/a.jpg")));
        store.remember_cached(&s, "content-key", cached("/cache/a.jpg"));
        assert_eq!(
            store.get(&s, "content-key").expect("transfer").state,
            TransferState::Completed
        );
        // LRU eviction or OS purge drops the cached copy; the old Completed
        // transfer row survives in memory.
        assert!(store.forget_cached(&s, "content-key"));
        assert!(store.cached_copy(&s, "content-key").is_none());

        // Manual Retry / auto-ensure with the freshest occurrence reference
        // must start a fresh generation instead of being a permanent no-op.
        let retry = store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-2",
                "a.jpg",
                "image/jpeg",
                TransferOrigin::Manual,
            )
            .expect("retry after eviction must enqueue a fresh generation");
        assert_ne!(retry, first);
        let transfer = store.get(&s, "content-key").expect("replacement transfer");
        assert_eq!(transfer.state, TransferState::Queued);
        assert_eq!(transfer.generation, retry);
        assert_eq!(transfer.attachment_ref, "ref-2");
        assert!(!transfer.verified);
        assert!(transfer.local_path.is_none());
        assert!(transfer.origin == TransferOrigin::Manual);
        // The old generation can no longer advance the replacement transfer.
        assert!(!store.complete(&s, "content-key", first, &outcome("/cache/a.jpg")));
        assert_eq!(
            store.get(&s, "content-key").expect("transfer").state,
            TransferState::Queued
        );
        // Completing the replacement with a real remembered copy restores the
        // genuine cache-hit short-circuit (no extra generation).
        assert!(store.complete(&s, "content-key", retry, &outcome("/cache/a2.jpg")));
        store.remember_cached(&s, "content-key", cached("/cache/a2.jpg"));
        assert!(store
            .begin_cached_download(
                &s,
                "content-key",
                "ref-3",
                "a.jpg",
                "image/jpeg",
                TransferOrigin::Manual,
            )
            .is_none());
    }
}
