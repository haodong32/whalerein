// Regressions for the pending-queue edit sheet lifecycle: an edited row that
// leaves the queue without a save in flight dismisses the sheet, while a save
// already in flight keeps the presenter mounted until its result settles.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Pending queue edit reconciliation")
struct QueueEditReconciliationTests {
    // MARK: - Queue id changes

    @Test("an edited item that leaves the queue with no save in flight dismisses the sheet")
    func vanishedItemWithoutSaveDismissesSheet() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: nil,
            queueItemIds: ["item-1"]
        )
        #expect(state.editingItemId == nil, "a started, promoted or removed row must close its edit sheet")
        #expect(state.savingItemId == nil)
    }

    @Test("an edited item whose queue empties without a save dismisses the sheet")
    func emptiedQueueWithoutSaveDismissesSheet() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: nil,
            queueItemIds: []
        )
        #expect(state.editingItemId == nil)
        #expect(state.savingItemId == nil)
    }

    @Test("a mid-save item consumed from the queue keeps the sheet mounted until the save settles")
    func midSaveConsumptionKeepsSheetUntilSettlement() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: "item-2",
            queueItemIds: ["item-1"]
        )
        #expect(state.editingItemId == "item-2", "the presenter must survive mid-save consumption")
        #expect(state.savingItemId == "item-2")
    }

    @Test("a mid-save last item consumed from the queue keeps the sheet mounted until the save settles")
    func midSaveConsumptionOfLastItemKeepsSheet() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: "item-2",
            queueItemIds: []
        )
        #expect(state.editingItemId == "item-2")
        #expect(state.savingItemId == "item-2")
    }

    @Test("an edited item that is still queued keeps its sheet")
    func stillQueuedItemKeepsSheet() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: nil,
            queueItemIds: ["item-1", "item-2", "item-3"]
        )
        #expect(state.editingItemId == "item-2")
        #expect(state.savingItemId == nil)
    }

    @Test("a stale save marker for a different item is cleared when the queue changes")
    func staleSaveMarkerForAnotherItemCleared() {
        let state = QueueEditReconciliation.reconcile(
            editingItemId: "item-2",
            savingItemId: "item-1",
            queueItemIds: ["item-2"]
        )
        #expect(state.editingItemId == "item-2")
        #expect(state.savingItemId == nil, "a save only ever belongs to the item being edited")
    }

    // MARK: - Save settlement

    @Test("a save that settled while its item was consumed dismisses the sheet on success")
    func midSaveConsumptionSettlesCleanlyOnSuccess() {
        let settled = QueueEditReconciliation.finishSave(
            editingItemId: "item-2",
            savingItemId: "item-2",
            savedItemId: "item-2",
            error: nil
        )
        #expect(settled.editingItemId == nil)
        #expect(settled.savingItemId == nil)
    }

    @Test("a save that settled with an error keeps the sheet open to report it and clears the in-flight marker")
    func midSaveConsumptionSettlesWithError() {
        let settled = QueueEditReconciliation.finishSave(
            editingItemId: "item-2",
            savingItemId: "item-2",
            savedItemId: "item-2",
            error: .errorConflict
        )
        #expect(settled.editingItemId == "item-2", "the sheet stays to show the failed save result")
        #expect(settled.savingItemId == nil, "the in-flight marker must clear when the task settles")
    }

    @Test("a failed save for a still-queued item keeps the sheet open and clears the marker")
    func ordinarySaveFailureKeepsSheet() {
        let settled = QueueEditReconciliation.finishSave(
            editingItemId: "item-2",
            savingItemId: "item-2",
            savedItemId: "item-2",
            error: .errorInvalidInput
        )
        #expect(settled.editingItemId == "item-2")
        #expect(settled.savingItemId == nil)
    }

    @Test("a late settlement from a superseded save leaves the newer edit untouched")
    func supersededSaveSettlementKeepsNewerEdit() {
        let settled = QueueEditReconciliation.finishSave(
            editingItemId: "item-3",
            savingItemId: "item-3",
            savedItemId: "item-2",
            error: nil
        )
        #expect(settled.editingItemId == "item-3")
        #expect(settled.savingItemId == "item-3")
    }

    @Test("a save settled after its edit was already dismissed still clears its in-flight marker")
    func settlementAfterDismissalClearsSavingMarker() {
        let settled = QueueEditReconciliation.finishSave(
            editingItemId: nil,
            savingItemId: "item-2",
            savedItemId: "item-2",
            error: nil
        )
        #expect(settled.editingItemId == nil)
        #expect(settled.savingItemId == nil)
    }
}
