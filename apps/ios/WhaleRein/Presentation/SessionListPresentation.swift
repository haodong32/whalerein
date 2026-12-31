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
        showsWorkspaceRail: Bool,
        showsActiveAgentChip: Bool = false
    ) -> CGFloat {
        let showsFilterRow = showsWorkspaceRail || showsActiveAgentChip
        switch (showsAgentsAttention, showsFilterRow) {
        case (true, true): return 88
        case (true, false): return 44
        case (false, true): return 52
        case (false, false): return 0
        }
    }

    /// True when the archived-sessions toggle belongs in the overflow menu.
    /// Keeps the toggle reachable while `showsArchived` is active even if the
    /// archived count drops to zero so the user can always hide archived rows.
    nonisolated static func showsArchivedControl(
        hostsPresentation: SessionListHostsPresentation,
        sessionOverlay: SessionListOverlay,
        showsArchived: Bool,
        archivedCount: UInt32
    ) -> Bool {
        guard hostsPresentation == .content else { return false }
        return showsArchived || (sessionOverlay == .content && archivedCount > 0)
    }
}

/// Pure presentation slice for the horizontal Workspace Rail.
struct WorkspaceRailSlice: Equatable {
    let totalCount: Int
    let railLimit: Int
    let showsDirectoryAnchor: Bool
    let displayed: [WorkspaceSummaryView]
    let coldSelectedCwd: String?
}

/// Path formatting, deduplication, deterministic ranking, rail slicing, and
/// multi-word search shared by the workspace rail, search strip, and projects
/// directory sheet.
enum WorkspaceAppearance {
    static let defaultRailLimit = 5
    static let maxPinnedRailLimit = 10

    /// Merge multi-Agent workspace entries sharing the same `cwd` so a folder
    /// used by multiple Agents appears once with combined session/active counts
    /// and symmetric, order-independent `instanceId` selection.
    nonisolated static func deduplicatedByCwd(
        _ workspaces: [WorkspaceSummaryView]
    ) -> [WorkspaceSummaryView] {
        var order: [String] = []
        var merged: [String: WorkspaceSummaryView] = [:]
        for item in workspaces {
            if let existing = merged[item.cwd] {
                let preferIncomingInstance: Bool
                if (item.activeCount > 0) != (existing.activeCount > 0) {
                    preferIncomingInstance = item.activeCount > 0
                } else if item.latestUpdatedAtUnixMs != existing.latestUpdatedAtUnixMs {
                    preferIncomingInstance = item.latestUpdatedAtUnixMs > existing.latestUpdatedAtUnixMs
                } else {
                    preferIncomingInstance = item.instanceId < existing.instanceId
                }
                merged[item.cwd] = WorkspaceSummaryView(
                    cwd: existing.cwd,
                    name: existing.name.isEmpty ? item.name : existing.name,
                    instanceId: preferIncomingInstance ? item.instanceId : existing.instanceId,
                    sessionCount: existing.sessionCount + item.sessionCount,
                    activeCount: existing.activeCount + item.activeCount,
                    latestUpdatedAtUnixMs: max(existing.latestUpdatedAtUnixMs, item.latestUpdatedAtUnixMs)
                )
            } else {
                order.append(item.cwd)
                merged[item.cwd] = item
            }
        }
        return order.compactMap { merged[$0] }
    }

    /// Priority-ranked unique workspaces: active > pinned > recent, then
    /// `latestUpdatedAtUnixMs` desc, `name` asc, and `cwd` asc tie-breaker.
    nonisolated static func ranked(
        _ workspaces: [WorkspaceSummaryView],
        pinnedCwds: Set<String>
    ) -> [WorkspaceSummaryView] {
        deduplicatedByCwd(workspaces).sorted { lhs, rhs in
            let leftRank = priorityRank(lhs, pinnedCwds: pinnedCwds)
            let rightRank = priorityRank(rhs, pinnedCwds: pinnedCwds)
            if leftRank != rightRank { return leftRank < rightRank }
            if lhs.latestUpdatedAtUnixMs != rhs.latestUpdatedAtUnixMs {
                return lhs.latestUpdatedAtUnixMs > rhs.latestUpdatedAtUnixMs
            }
            let nameOrder = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
            if nameOrder != .orderedSame { return nameOrder == .orderedAscending }
            return lhs.cwd < rhs.cwd
        }
    }

    /// Compute the Top-N Workspace Rail slice, promoting a cold selected
    /// workspace to index 0 while preserving the total rail cap.
    nonisolated static func railSlice(
        from workspaces: [WorkspaceSummaryView],
        selectedCwd: String?,
        pinnedCwds: Set<String>
    ) -> WorkspaceRailSlice {
        let rankedAll = ranked(workspaces, pinnedCwds: pinnedCwds)
        let pinnedCount = rankedAll.filter { pinnedCwds.contains($0.cwd) }.count
        let limit = min(maxPinnedRailLimit, max(defaultRailLimit, pinnedCount))
        let showsAnchor = rankedAll.count > limit
        let top = Array(rankedAll.prefix(limit))
        guard let selectedCwd,
              let selected = rankedAll.first(where: { $0.cwd == selectedCwd }),
              !top.contains(where: { $0.cwd == selectedCwd })
        else {
            return WorkspaceRailSlice(
                totalCount: rankedAll.count,
                railLimit: limit,
                showsDirectoryAnchor: showsAnchor,
                displayed: top,
                coldSelectedCwd: nil
            )
        }
        return WorkspaceRailSlice(
            totalCount: rankedAll.count,
            railLimit: limit,
            showsDirectoryAnchor: showsAnchor,
            displayed: [selected] + top.prefix(max(0, limit - 1)),
            coldSelectedCwd: selected.cwd
        )
    }

    /// Multi-word whitespace-split AND search across workspace `name` and
    /// `cwd`, matching Core's `matches_session_query` semantics.
    nonisolated static func matching(
        _ workspaces: [WorkspaceSummaryView],
        query: String,
        limit: Int? = nil
    ) -> [WorkspaceSummaryView] {
        let tokens = query
            .lowercased()
            .split(whereSeparator: \.isWhitespace)
            .map(String.init)
        guard !tokens.isEmpty else { return [] }
        let matched = deduplicatedByCwd(workspaces).filter { workspace in
            let name = workspace.name.lowercased()
            let cwd = workspace.cwd.lowercased()
            return tokens.allSatisfy { name.contains($0) || cwd.contains($0) }
        }
        if let limit { return Array(matched.prefix(limit)) }
        return matched
    }

    /// Compact disambiguated path showing the last two components (e.g.
    /// `.../workspace/whalerein`) so worktrees and similarly named folders stay
    /// distinguishable on narrow screens.
    nonisolated static func shortPath(_ raw: String) -> String {
        let parts = raw.split(whereSeparator: { $0 == "/" || $0 == "\\" })
        guard parts.count > 2 else { return raw }
        return ".../\(parts[parts.count - 2])/\(parts[parts.count - 1])"
    }

    private nonisolated static func priorityRank(
        _ workspace: WorkspaceSummaryView,
        pinnedCwds: Set<String>
    ) -> Int {
        if workspace.activeCount > 0 { return 0 }
        if pinnedCwds.contains(workspace.cwd) { return 1 }
        return 2
    }
}

/// Lightweight local persistence for user-pinned project directories.
enum WorkspacePinStorage {
    static let appStorageKey = "sessions.pinnedWorkspaces.v1"

    nonisolated static func decode(_ raw: String) -> Set<String> {
        guard !raw.isEmpty else { return [] }
        return Set(raw.split(separator: "\n").map(String.init))
    }

    nonisolated static func encode(_ cwds: Set<String>) -> String {
        cwds.sorted().joined(separator: "\n")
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
