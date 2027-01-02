// Reconciliation policy for the pending-queue edit sheet.
//
// `ComposerView` hosts the edit sheet so consuming the last queued item during
// a save does not tear down the presenter and discard the user's edit or the
// save error. The queue can also change while no save is in flight — the Host
// starts or promotes the item, or another client removes it — and the sheet
// belongs to that row: it must dismiss with the row instead of letting Save
// dispatch an edit for a missing item.

import Foundation

/// Platform-local edit sheet state owned by `ComposerView`.
struct QueueEditState: Equatable, Sendable {
    var editingItemId: String?
    var savingItemId: String?
}

enum QueueEditReconciliation {
    /// Reconciles the presented edit sheet with the live pending-queue item ids.
    ///
    /// The edit stays open while its item is still queued. When the item
    /// disappears it stays open only if a save for that same item is in flight,
    /// so the presenter survives mid-save consumption long enough to report the
    /// result. Otherwise the sheet dismisses with the row.
    static func reconcile(
        editingItemId: String?,
        savingItemId: String?,
        queueItemIds: [String]
    ) -> QueueEditState {
        var state = QueueEditState(editingItemId: editingItemId, savingItemId: savingItemId)
        // A save only ever belongs to the item currently being edited; a
        // leftover marker for another item is stale.
        if state.savingItemId != state.editingItemId {
            state.savingItemId = nil
        }
        guard let editingItemId = state.editingItemId else { return state }
        let isStillQueued = queueItemIds.contains(editingItemId)
        // Mid-save consumption keeps the presenter mounted while the save for
        // this item is in flight so its result can be reported. Any other
        // disappearance is a vanished row: dismiss the sheet with it.
        if !isStillQueued, state.savingItemId != editingItemId {
            state.editingItemId = nil
        }
        return state
    }

    /// Applies the settlement of the save task for `savedItemId`.
    ///
    /// The in-flight marker clears whoever owned it; a successful save dismisses
    /// the sheet, while a failed save keeps it open so the localized error stays
    /// visible and the user can cancel or retry.
    static func finishSave(
        editingItemId: String?,
        savingItemId: String?,
        savedItemId: String,
        error: L10nKey?
    ) -> QueueEditState {
        var state = QueueEditState(editingItemId: editingItemId, savingItemId: savingItemId)
        if state.savingItemId == savedItemId {
            state.savingItemId = nil
        }
        if state.editingItemId == savedItemId, error == nil {
            state.editingItemId = nil
        }
        return state
    }
}
