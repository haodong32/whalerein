// At-most-once confirmation state for the remote-browser sheets.
//
// Core's `ApplySelection` closes the browser page. A second dispatch for the
// same opened page therefore reads a closed browser and replaces the draft's
// remote references with an empty selection, wiping the attachments the first
// confirmation just applied. The sheet owns one confirmation at a time: the
// toolbar confirm disables from the first activation until dismissal, and a
// repeated activation (double tap while the first apply is in flight) is
// ignored. Core remains the owner of the selection and draft mutation.

import Foundation
import Observation

@MainActor
@Observable
final class RemoteBrowserSheetModel {
    /// True while the first confirmation's apply dispatch is in flight.
    private(set) var isApplying = false
    /// True once the sheet's confirm, cancel or offline-path decision was made.
    private(set) var isResolved = false
    /// True when the browser was opened with existing draft cards selected, so
    /// confirming an empty selection is the deliberate "clear all" replacement.
    private(set) var allowsEmptyConfirm = false

    /// Seeds the empty-confirm contract from the draft cards the browser opens
    /// with: only `+` → Host Files seeded with existing remote cards may
    /// confirm an empty selection.
    func prepare(
        draftRemotePaths: [String],
        mode: RemoteBrowserMode,
        seedFromDraftCards: Bool
    ) {
        let seedPaths = RemoteBrowserSeed.paths(
            draftRemotePaths: draftRemotePaths,
            mode: mode,
            seedFromDraftCards: seedFromDraftCards
        )
        allowsEmptyConfirm = RemoteBrowserSeed.allowsEmptyConfirm(seedPaths: seedPaths)
    }

    /// The toolbar confirm button is disabled from the first activation until
    /// the sheet is dismissed.
    var disablesConfirm: Bool { isResolved }

    /// `onDisappear` closes the browser only for an interactive dismissal
    /// (swipe-down) that never confirmed, cancelled or applied an offline path.
    var closesBrowserOnDisappear: Bool { !isResolved }

    /// Starts the one allowed confirmation. Returns false for any activation
    /// after the first, so a double tap cannot dispatch a second apply.
    @discardableResult
    func beginConfirm() -> Bool {
        guard !isResolved else { return false }
        isResolved = true
        isApplying = true
        return true
    }

    /// Runs the apply once and dismisses the sheet. A repeated call while the
    /// first apply is in flight, or after it finished, is ignored.
    func confirm(
        apply: @escaping @MainActor () async -> Void,
        dismiss: @escaping @MainActor () -> Void
    ) {
        guard beginConfirm() else { return }
        Task { @MainActor in
            await apply()
            isApplying = false
            dismiss()
        }
    }

    /// Marks the sheet resolved before a cancel or offline-path dismissal that
    /// closes the browser itself, so `onDisappear` does not close it twice.
    func markResolved() {
        isResolved = true
        isApplying = false
    }
}
