// Committed-history traversal: older pages, fresh traversal and exact reads.
//
// Kept out of the model file so the facade stays navigable; it still mutates
// the one conversation state through the properties declared there.

import Foundation
import WhaleReinMobile

@MainActor
extension ConversationModel {
    // MARK: - Committed history

    var history: HistoryFacet {
        get { state.historyFacet }
        set { state.historyFacet = newValue }
    }

    var canLoadOlderHistory: Bool {
        !isClosed
            && activeCapabilities.supportsHistoryPage
            && loadState == .loaded
            && !history.complete
            && !history.loading
            && !history.needsFreshTraversal
            && history.continuation != nil
    }

    var canLoadFreshHistory: Bool {
        activeCapabilities.supportsHistoryPage
            && history.needsFreshTraversal
            && !history.loading
            && loadState == .loaded
    }

    var historyProvenanceKey: L10nKey? {
        switch history.provenance {
        case .online: return .conversationHistoryOnline
        case .cache: return .conversationHistoryCache
        case .unavailable: return .conversationHistoryUnavailable
        case nil: return nil
        }
    }

    /// Live tool previews stay until their authoritative committed block
    /// arrives; a committed identity always wins.
    var visibleLiveToolActivities: [ToolActivity] {
        let committed = Set(
            messages.flatMap { message in
                message.blocks.compactMap { $0.toolActivity?.callId }
            }
        )
        return liveToolActivities.filter { !committed.contains($0.callId) }
    }

    var showsHistoryContinuation: Bool {
        history.didAutoFill && canLoadOlderHistory && history.errorKey == nil
    }

    func updateHistoryViewport(canScroll: Bool) async {
        if history.canScroll != canScroll { history.canScroll = canScroll }
        guard !canScroll, !history.didAutoFill,
              state.messages.count <= 1,
              canLoadOlderHistory, history.errorKey == nil else { return }
        history.didAutoFill = true
        await loadOlderHistory()
    }

    /// Loads one continuation from the currently accepted observation. The
    /// shared controller owns the traversal continuity; the view only forwards
    /// the request.
    func loadOlderHistory() async {
        guard let appState, state.isLoaded, !historyLoadInFlight,
              !history.loading else { return }
        if state.messages.count > 1 {
            historyLoadInFlight = true
            history.loading = true
            try? await Task.sleep(nanoseconds: 6_000_000_000)
        }
        try? await appState.dispatch(.loadOlderHistory)
        historyLoadInFlight = false
        history.loading = false
    }

    func loadFreshHistory() async {
        guard canLoadFreshHistory, !isReconnecting else { return }
        invalidateHistoryTraversal()
        history.errorKey = nil
        await reconnectWatch()
        if watchEnded {
            history.needsFreshTraversal = true
            history.errorKey = errorKey ?? .commonError
        }
    }

    func invalidateHistoryTraversal() {
        state.invalidateHistoryTraversal()
    }
}
