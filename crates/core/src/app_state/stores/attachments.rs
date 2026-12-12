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
    /// Monotonic identity of the current task for each reference. A restarted
    /// download gets a new generation so the previous task's late progress or
    /// terminal result cannot mutate it.
    current_generation: HashMap<String, u64>,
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

    pub(crate) fn get(&self, attachment_ref: &str) -> Option<&AttachmentTransfer> {
        self.transfers
            .iter()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
    }

    /// Insert a queued download unless the same attachment is already running.
    ///
    /// A completed or failed transfer may be restarted; a queued or running one
    /// is never duplicated. The returned generation fences late updates from a
    /// previous task for the same reference.
    pub(crate) fn begin_download(
        &mut self,
        session: &SessionRef,
        attachment_ref: &str,
        name: &str,
        media_type: &str,
    ) -> Option<u64> {
        if self.get(attachment_ref).is_some_and(|transfer| {
            matches!(
                transfer.state,
                TransferState::Queued | TransferState::Running
            )
        }) {
            return None;
        }
        self.next_generation += 1;
        let generation = self.next_generation;
        self.transfers
            .retain(|transfer| transfer.attachment_ref != attachment_ref);
        self.current_generation
            .insert(attachment_ref.to_owned(), generation);
        self.transfers.push(AttachmentTransfer {
            attachment_ref: attachment_ref.to_owned(),
            session: Some(session.clone()),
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
        });
        self.bump();
        Some(generation)
    }

    /// Whether `generation` still identifies the current task for the reference.
    pub(crate) fn is_current_generation(&self, attachment_ref: &str, generation: u64) -> bool {
        self.current_generation.get(attachment_ref) == Some(&generation)
    }

    pub(crate) fn progress(
        &mut self,
        attachment_ref: &str,
        generation: u64,
        received: u64,
        total: u64,
    ) -> bool {
        if !self.is_current_generation(attachment_ref, generation) {
            return false;
        }
        let Some(transfer) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
        else {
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

    pub(crate) fn complete(
        &mut self,
        attachment_ref: &str,
        generation: u64,
        outcome: &DownloadOutcome,
    ) -> bool {
        if !self.is_current_generation(attachment_ref, generation) {
            return false;
        }
        let Some(transfer) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
        else {
            return false;
        };
        if matches!(
            transfer.state,
            TransferState::Completed | TransferState::Failed | TransferState::Cancelled
        ) {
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
        self.current_generation.remove(attachment_ref);
        self.bump();
        true
    }

    pub(crate) fn fail(&mut self, attachment_ref: &str, generation: u64, error: AppError) -> bool {
        if !self.is_current_generation(attachment_ref, generation) {
            return false;
        }
        let Some(transfer) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
        else {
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
        self.current_generation.remove(attachment_ref);
        self.bump();
        true
    }

    pub(crate) fn cancel(&mut self, attachment_ref: &str) -> bool {
        let Some(transfer) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
        else {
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
        self.current_generation.remove(attachment_ref);
        self.bump();
        true
    }

    /// Cancel only when `generation` still identifies the active transfer.
    pub(crate) fn cancel_generation(&mut self, attachment_ref: &str, generation: u64) -> bool {
        if !self.is_current_generation(attachment_ref, generation) {
            return false;
        }
        self.cancel(attachment_ref)
    }

    pub(crate) fn record_export(
        &mut self,
        attachment_ref: &str,
        outcome: AppExportOutcome,
    ) -> bool {
        let Some(transfer) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.attachment_ref == attachment_ref)
        else {
            return false;
        };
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
    pub(crate) fn is_active(&self, attachment_ref: &str) -> bool {
        self.get(attachment_ref).is_some_and(|transfer| {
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
        let generation = store
            .begin_download(&session(), "ref", "image.png", "image/png")
            .expect("generation");
        assert!(store.is_active("ref"));
        assert!(store.progress("ref", generation, 4, 10));
        let transfer = store.get("ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Running);
        assert_eq!(transfer.received, 4);
        assert!(store.complete("ref", generation, &outcome("/tmp/image.png")));
        let transfer = store.get("ref").expect("transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert!(transfer.verified);
        assert_eq!(transfer.local_path.as_deref(), Some("/tmp/image.png"));
        assert!(!store.is_active("ref"));
    }

    #[test]
    fn duplicate_starts_are_ignored_while_active() {
        let mut store = AttachmentStore::default();
        store
            .begin_download(&session(), "ref", "a", "text/plain")
            .expect("generation");
        let revision = store.revision();
        assert!(store
            .begin_download(&session(), "ref", "a", "text/plain")
            .is_none());
        assert_eq!(store.revision(), revision);
        store.cancel("ref");
        assert!(store
            .begin_download(&session(), "ref", "a", "text/plain")
            .is_some());
        assert_eq!(
            store.get("ref").expect("transfer").state,
            TransferState::Queued
        );
    }

    #[test]
    fn terminal_states_ignore_late_progress() {
        let mut store = AttachmentStore::default();
        let generation = store
            .begin_download(&session(), "ref", "a", "text/plain")
            .expect("generation");
        store.fail("ref", generation, AppError::from_code("timeout"));
        assert!(!store.progress("ref", generation, 1, 2));
        assert!(store.get("ref").expect("transfer").error.is_some());
        assert!(!store.cancel("ref"));
    }

    #[test]
    fn terminal_transfers_ignore_late_completion_and_failure() {
        let mut store = AttachmentStore::default();
        let cancelled = store
            .begin_download(&session(), "cancelled", "a", "text/plain")
            .expect("generation");
        assert!(store.cancel("cancelled"));
        assert!(!store.complete("cancelled", cancelled, &outcome("/tmp/a")));
        assert!(!store.fail("cancelled", cancelled, AppError::from_code("timeout")));
        let transfer = store.get("cancelled").expect("cancelled transfer");
        assert_eq!(transfer.state, TransferState::Cancelled);
        assert!(transfer.local_path.is_none());
        assert!(transfer.result.is_none());

        let completed = store
            .begin_download(&session(), "completed", "a", "text/plain")
            .expect("generation");
        assert!(store.complete("completed", completed, &outcome("/tmp/a")));
        assert!(!store.fail("completed", completed, AppError::from_code("timeout")));
        let transfer = store.get("completed").expect("completed transfer");
        assert_eq!(transfer.state, TransferState::Completed);
        assert!(transfer.error.is_none());
    }

    #[test]
    fn a_restarted_download_is_not_finished_by_the_previous_task() {
        let mut store = AttachmentStore::default();
        let old = store
            .begin_download(&session(), "ref", "old", "text/plain")
            .expect("old generation");
        assert!(store.cancel("ref"));
        let new = store
            .begin_download(&session(), "ref", "new", "text/plain")
            .expect("new generation");
        assert_ne!(old, new);
        assert!(!store.complete("ref", old, &outcome("/tmp/old")));
        assert!(!store.progress("ref", old, 1, 2));
        assert!(!store.fail("ref", old, AppError::from_code("timeout")));
        assert!(!store.cancel_generation("ref", old));
        let transfer = store.get("ref").expect("new transfer");
        assert_eq!(transfer.state, TransferState::Queued);
        assert!(transfer.result.is_none());
        assert!(store.complete("ref", new, &outcome("/tmp/new")));
    }

    #[test]
    fn cancelling_marks_the_transfer_without_losing_it() {
        let mut store = AttachmentStore::default();
        store
            .begin_download(&session(), "ref", "a", "text/plain")
            .expect("generation");
        assert!(store.cancel("ref"));
        assert_eq!(
            store.get("ref").expect("transfer").state,
            TransferState::Cancelled
        );
        assert!(!store.cancel("ref"));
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
        let generation = store
            .begin_download(&session(), "ref", "a", "text/plain")
            .expect("generation");
        store.complete("ref", generation, &outcome("/tmp/a"));
        assert!(store.record_export("ref", AppExportOutcome::Exported));
        assert_eq!(
            store.get("ref").expect("transfer").export,
            Some(AppExportOutcome::Exported)
        );
        assert!(!store.record_export("missing", AppExportOutcome::Failed));
        assert!(!store.progress("missing", 0, 1, 2));
        assert!(!store.complete("missing", 0, &outcome("/x")));
        assert!(!store.fail("missing", 0, AppError::from_code("internal_error")));
    }
}
