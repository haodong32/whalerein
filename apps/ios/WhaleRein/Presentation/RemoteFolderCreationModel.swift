// New Folder row state for the remote Host browser header.
//
// Folder creation is a reportable mutation: `createRemoteFolder` returns nil on
// success or localized failure copy in the user's language. The row stays open
// with the user's draft on failure, shows the inline error and allows
// edit/retry/close; only a confirmed success clears the draft and closes it.

import Foundation
import Observation

@MainActor
@Observable
final class RemoteFolderCreationModel {
    /// User's current input for the New Folder row.
    var draft: String = ""
    /// Whether the inline New Folder row is open.
    private(set) var isShowingRow = false
    /// True while the create dispatch is in flight; disables Create.
    private(set) var isCreating = false
    /// Localized inline failure copy; cleared on edit, retry, close, navigation
    /// or success.
    private(set) var errorMessage: String?

    /// Invalidates an in-flight attempt when the row closes or the directory
    /// changes so a late result cannot repaint a newer state.
    private var attemptEpoch: UInt64 = 0

    var trimmedName: String {
        draft.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Create is enabled only for a non-blank name when no create is in flight.
    var canSubmit: Bool {
        isShowingRow && !isCreating && !trimmedName.isEmpty
    }

    func toggleRow() {
        if isShowingRow {
            closeRow()
        } else {
            openRow()
        }
    }

    func openRow() {
        isShowingRow = true
        errorMessage = nil
    }

    /// Closing the row discards only the failure copy; the draft stays so the
    /// user can reopen and keep editing it. An in-flight attempt is detached.
    func closeRow() {
        isShowingRow = false
        errorMessage = nil
        invalidateAttempt()
    }

    /// Editing the name clears a stale error; a new attempt uses the new text.
    func updateDraft(_ text: String) {
        draft = text
        errorMessage = nil
    }

    /// The directory changed underneath the row: clear stale feedback and
    /// detach an in-flight attempt so its result cannot surface in the new
    /// directory.
    func navigationDidChange() {
        errorMessage = nil
        invalidateAttempt()
    }

    /// Submits the trimmed name through the bridge's reportable create action.
    /// On failure the row stays open with the draft intact and the localized
    /// error inline; on success the draft clears and the row closes.
    func submit(create: @escaping @MainActor (String) async -> String?) async {
        guard isShowingRow, !isCreating else { return }
        let name = trimmedName
        guard !name.isEmpty else { return }
        let epoch = attemptEpoch
        isCreating = true
        errorMessage = nil
        let failure = await create(name)
        guard attemptEpoch == epoch, isShowingRow else { return }
        isCreating = false
        if let failure {
            errorMessage = failure
        } else {
            draft = ""
            isShowingRow = false
            errorMessage = nil
        }
    }

    private func invalidateAttempt() {
        attemptEpoch &+= 1
        isCreating = false
    }
}
