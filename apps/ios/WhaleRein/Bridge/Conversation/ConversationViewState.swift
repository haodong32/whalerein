// SwiftUI-facing view state for one conversation screen.
//
// The Rust `AppController` owns every cross-platform conversation rule; this
// value only keeps the projected view state the SwiftUI tree renders. The
// transitions below are the small local updates the view layer still owns
// (load flags, optimistic command lifecycle and paged-history indicators) and
// never perform IO or read the clock.

import Foundation

/// The one view state value of the conversation screen. Supporting dimensions
/// live in `ConversationValues.swift`.
struct ConversationViewState: Equatable, Sendable {
    /// Nil until the Source reports capabilities. Sending stays disabled
    /// rather than optimistically assuming every Source can accept a turn.
    var capabilities: SessionCapabilities?

    /// Internal rendering fallback; it never authorizes a mutation.
    var activeCapabilities: SessionCapabilities { capabilities ?? .idle }
    var lifecycle: CommandLifecycle = .idle
    var queue: QueueState = .unavailable
    var messages: [ConversationMessage] = []
    var approvals: [Approval] = []
    var question = QuestionFacet()
    var historyFacet = HistoryFacet()
    var viewport = ScrollAnchorState()
    var previewFacet = PreviewFacet()
    var approvalFacet = ApprovalFacet()
    var operation = OperationFacet()
    /// Terminal receipt of the most recent command, for the status row.
    var lastReceipt: CommandReceipt?
    /// Which command the last receipt belongs to (send or stop).
    var lastCommandKind: PendingCommand.Kind?
    /// A definite local/service failure. A settlement receipt is not an error.
    var commandError: AppErrorCode?
    var loadError: AppErrorCode?
    var isLoading = false
    var isLoaded = false
    var watch = WatchFacet()

    // MARK: - Local transitions

    mutating func beginLoad() {
        loadError = nil
        isLoaded = false
        isLoading = true
    }

    mutating func failLoad(_ code: AppErrorCode) {
        loadError = code
        isLoaded = false
        isLoading = false
    }

    mutating func applyLoadedCapabilities(_ next: SessionCapabilities) {
        capabilities = next
        if !next.supportsQueueRead {
            queue = .unavailable
        }
    }

    /// Any non-uncertain service receipt is terminal, including a
    /// Core-rejected one. It is a settlement, not a local error. A reconciled
    /// uncertain command settles here too.
    mutating func settle(_ command: PendingCommand, receipt: CommandReceipt) {
        guard command.id == lifecycle.pending?.id else { return }
        lifecycle = .delivered(receipt)
        lastReceipt = receipt
        commandError = nil
    }

    mutating func invalidateHistoryTraversal() {
        historyFacet.traversal &+= 1
        historyFacet.loading = false
        historyFacet.continuation = nil
        historyFacet.baselineContinuation = nil
        historyFacet.needsFreshTraversal = false
        historyFacet.awaitsOnlineReplacement = false
    }
}