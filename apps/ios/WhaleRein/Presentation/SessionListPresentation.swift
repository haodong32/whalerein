// Session-list presentation decisions kept out of `SessionListView.swift`
// so the view stays inside the file-size budget. These are pure/static
// helpers; the views render their results.

import SwiftUI
import WhaleReinMobile

/// Where the root session list overlay should come from.
enum SessionListOverlay: Equatable {
    case content
    case loading
    case failed
    /// Confirmed empty and genuinely unfiltered.
    case empty
    /// The Hub is reachable, but no Agent is enabled on this computer.
    case noEnabledAgents
    /// No rows match the active Agent/workspace/search scope.
    case filteredEmpty
    /// No rows match the active search; the search field owns the copy.
    case searchEmpty
    /// Rows exist but every match is archived and archived rows are hidden.
    case archivedOnly
}

/// Host-load presentation for the session list overlay.
enum SessionListHostsPresentation: Equatable {
    case content
    case loading
    case failed
    /// `.ready` with an authoritative empty Host list.
    case noHosts
}

/// Rules for the root session list overlays and header layout.
enum SessionListPresentation {
    /// True when the content page must keep the list surface instead of
    /// claiming an empty result: rows are visible, or a zero-row refresh failed
    /// and its inline retry row is still on screen. "No matches" would be a
    /// claim a failed refresh cannot back up.
    nonisolated static func contentOutranksEmptyCopy(
        visibleRowCount: Int,
        hasInlineError: Bool
    ) -> Bool {
        visibleRowCount > 0 || hasInlineError
    }

    /// Navigation title for the selected Host, with the `.local` mDNS suffix
    /// trimmed for readability. Falls back to the switcher title while no Host
    /// is loaded.
    nonisolated static func hostDisplayTitle(_ host: HostRow?) -> String {
        cleanHostName(host?.displayName ?? L10n.switcherTitle.string)
    }

    /// Trim the `.local` mDNS suffix the Hub advertises. Kept here so the
    /// screen title and the switcher menu labels cannot drift.
    nonisolated static func cleanHostName(_ raw: String) -> String {
        if raw.hasSuffix(".local"), raw.count > 6 {
            return String(raw.dropLast(6))
        }
        return raw
    }

    /// Top inset reserving space for the visible list header chrome above a
    /// centered state overlay so pills remain tappable.
    nonisolated static func overlayTopClearance(
        showsAgentsAttention: Bool,
        showsWorkspaceRail: Bool
    ) -> CGFloat {
        switch (showsAgentsAttention, showsWorkspaceRail) {
        case (true, true): return 88
        case (true, false): return 44
        case (false, true): return 52
        case (false, false): return 0
        }
    }
}

extension SessionListPresentation {
    /// Classify the Host-load strip. An empty list is only authoritative after
    /// a successful load; `.idle`/`.loading` stay loading and a failed load
    /// reports the failure rather than claiming the account has no Hosts.
    nonisolated static func hostsOverlayState(
        hostsEmpty: Bool,
        loadStatus: LoadStatus,
        loadError: ErrorCode?
    ) -> SessionListHostsPresentation {
        guard hostsEmpty else { return .content }
        switch loadStatus {
        case .failed:
            return .failed
        case .ready:
            return loadError == nil ? .noHosts : .failed
        case .idle, .loading:
            // A retry in flight outranks the previous attempt's retained error.
            return .loading
        }
    }

    /// Pure overlay decision for the root list, kept separate from SwiftUI so
    /// the filtered and archived empty states stay testable.
    nonisolated static func sessionOverlayState(
        displayState: SessionListDisplayState,
        emptyReason: SessionListEmptyReason?,
        visibleRowCount: Int,
        filterActive: Bool,
        isSearching: Bool,
        hasInlineError: Bool
    ) -> SessionListOverlay {
        switch displayState {
        case .loading:
            return .loading
        case .failed:
            return .failed
        case .empty:
            switch emptyReason {
            case .archivedOnly:
                return .archivedOnly
            case .filtered:
                return isSearching ? .searchEmpty : .filteredEmpty
            case .noEnabledAgents:
                return .noEnabledAgents
            case nil:
                return .empty
            }
        case .content:
            // Rows, or a pending inline refresh error, both outrank empty copy.
            if SessionListPresentation.contentOutranksEmptyCopy(
                visibleRowCount: visibleRowCount,
                hasInlineError: hasInlineError
            ) {
                return .content
            }
            switch emptyReason {
            case .archivedOnly:
                return .archivedOnly
            case .filtered:
                return isSearching ? .searchEmpty : .filteredEmpty
            case .noEnabledAgents:
                return .noEnabledAgents
            case nil:
                if isSearching { return .searchEmpty }
                return filterActive ? .filteredEmpty : .content
            }
        }
    }
}
