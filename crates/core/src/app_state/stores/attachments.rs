//! Attachment store: verified downloads and native export outcomes.

use std::collections::HashMap;

use crate::api::DownloadOutcome;

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppAttachmentDescriptor, AppExportOutcome, AttachmentResult, AttachmentTransfer,
    AttachmentsSnapshot, SessionRef, TransferDirection, TransferState,
};

#[derive(Default)]
pub(crate) struct AttachmentStore {
    revision: u64,
    transfers: Vec<AttachmentTransfer>,
    descriptors: Vec<AppAttachmentDescriptor>,
    /// Monotonic identity of the current task for each `(session, attachment_ref)`.
    /// A restarted download gets a new generation so the previous task's late
    /// progress or terminal result cannot mutate it.
    current_generation: HashMap<(SessionRef, String), u64>,
    next_generation: u64,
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

    fn transfer_key(session: &SessionRef, attachment_ref: &str) -> (SessionRef, String) {
        (session.clone(), attachment_ref.to_owned())
    }

    pub(crate) fn get(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
    ) -> Option<&AttachmentTransfer> {
        self.transfers.iter().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        })
    }

    /// Drop every identity-scoped transfer and descriptor while keeping the
    /// generation counter monotonic so cancelled tasks stay fenced.
    pub(crate) fn reset_identity(&mut self) {
        self.transfers.clear();
        self.descriptors.clear();
        self.current_generation.clear();
        self.bump();
    }

    /// Drop transfers, descriptors and task fences for Hosts removed by a Cloud
    /// account change while leaving locally paired Hosts untouched.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        if removed_hosts.is_empty() {
            return;
        }
        let transfers_before = self.transfers.len();
        let descriptors_before = self.descriptors.len();
        let generations_before = self.current_generation.len();
        self.transfers.retain(|transfer| {
            !removed_hosts
                .iter()
                .any(|host| host == &transfer.session.host_id)
        });
        self.descriptors.retain(|descriptor| {
            !removed_hosts
                .iter()
                .any(|host| host == &descriptor.session.host_id)
        });
        self.current_generation
            .retain(|(session, _), _| !removed_hosts.iter().any(|host| host == &session.host_id));
        if self.transfers.len() != transfers_before
            || self.descriptors.len() != descriptors_before
            || self.current_generation.len() != generations_before
        {
            self.bump();
        }
    }

    /// Insert a queued download unless the same `(session, attachment_ref)` is
    /// already running.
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
        if self.get(session, attachment_ref).is_some_and(|transfer| {
            matches!(
                transfer.state,
                TransferState::Queued | TransferState::Running
            )
        }) {
            return None;
        }
        self.next_generation += 1;
        let generation = self.next_generation;
        self.transfers.retain(|transfer| {
            &transfer.session != session || transfer.attachment_ref != attachment_ref
        });
        self.current_generation
            .insert(Self::transfer_key(session, attachment_ref), generation);
        self.transfers.push(AttachmentTransfer {
            attachment_ref: attachment_ref.to_owned(),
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
        let Some(transfer) = self.transfers.iter_mut().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        }) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed | TransferState::Cancelled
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
        let Some(transfer) = self.transfers.iter_mut().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        }) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed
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
        let Some(transfer) = self.transfers.iter_mut().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        }) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed | TransferState::Cancelled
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
        let Some(transfer) = self.transfers.iter_mut().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        }) else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed | TransferState::Cancelled
        ) {
            return false;
        }
        transfer.state = TransferState::Cancelled;
        transfer.error = Some(AppError::new(crate::app_state::error::ErrorCode::Cancelled));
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
        let Some(transfer) = self.transfers.iter_mut().find(|transfer| {
            &transfer.session == session && transfer.attachment_ref == attachment_ref
        }) else {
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
}
