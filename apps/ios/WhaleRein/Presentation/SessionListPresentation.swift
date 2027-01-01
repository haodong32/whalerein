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

/// Actions offered by the confirmed healthy-empty session overlay.
enum SessionEmptyAction: Equatable {
    case create
    case retry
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

    /// Compute the Top-N Workspace Rail slice.
    ///
    /// Pinned workspaces keep guaranteed slots up to the rail cap; the cap
    /// grows from `defaultRailLimit` to fit every pinned workspace and every
    /// active unpinned workspace, up to `maxPinnedRailLimit`. When the cap
    /// cannot hold them all, pins win the available slots (highest-ranked
    /// first), then active unpinned workspaces by rank/recency, then recent
    /// workspaces. The chosen slice is rendered in the documented activity
    /// order: active > pinned > recent.
    ///
    /// A cold selected workspace is promoted to index 0 while preserving the
    /// total rail cap. Promotion evicts a non-pinned slot first and drops a
    /// pinned slot only when every slot is pinned.
    nonisolated static func railSlice(
        from workspaces: [WorkspaceSummaryView],
        selectedCwd: String?,
        pinnedCwds: Set<String>
    ) -> WorkspaceRailSlice {
        let rankedAll = ranked(workspaces, pinnedCwds: pinnedCwds)
        let pinned = rankedAll.filter { pinnedCwds.contains($0.cwd) }
        let activeUnpinned = rankedAll.filter {
            !pinnedCwds.contains($0.cwd) && $0.activeCount > 0
        }
        let limit = min(
            maxPinnedRailLimit,
            max(defaultRailLimit, pinned.count + activeUnpinned.count)
        )
        let showsAnchor = rankedAll.count > limit
        // Reserve slots for pinned workspaces first, then active unpinned
        // workspaces, then fill the rest from the overall ranked order.
        var pickedCwds: Set<String> = []
        for candidate in pinned + activeUnpinned + rankedAll where pickedCwds.count < limit {
            pickedCwds.insert(candidate.cwd)
        }
        let top = rankedAll.filter { pickedCwds.contains($0.cwd) }
        guard let selectedCwd,
              let selected = rankedAll.first(where: { $0.cwd == selectedCwd }),
              !pickedCwds.contains(selectedCwd)
        else {
            return WorkspaceRailSlice(
                totalCount: rankedAll.count,
                railLimit: limit,
                showsDirectoryAnchor: showsAnchor,
                displayed: top,
                coldSelectedCwd: nil
            )
        }
        var retained = top
        if retained.count >= limit {
            if let unpinnedIndex = retained.lastIndex(where: { !pinnedCwds.contains($0.cwd) }) {
                retained.remove(at: unpinnedIndex)
            } else {
                retained.removeLast()
            }
        }
        return WorkspaceRailSlice(
            totalCount: rankedAll.count,
            railLimit: limit,
            showsDirectoryAnchor: showsAnchor,
            displayed: [selected] + retained,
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

    /// Subtitle label for a workspace row in the Projects directory sheet.
    ///
    /// The row renders this label with one middle truncation over the full
    /// cwd; pre-shortening here would stack a second ellipsis on top of the
    /// first and shatter the parent folder that distinguishes worktrees.
    nonisolated static func projectsPathLabel(_ raw: String) -> String {
        raw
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
    /// Actions the healthy-empty session overlay offers. `Retry` is a failure /
    /// offline recovery action, not a next step for a confirmed healthy empty
    /// list; an online Host offers creation when create support is ready.
    nonisolated static func emptyStateActions(
        hostIsOnline: Bool,
        canCreateSession: Bool
    ) -> [SessionEmptyAction] {
        guard hostIsOnline else { return [.retry] }
        if canCreateSession { return [.create] }
        return []
    }

    /// Refresh the visible Host's session page and reconcile its create support
    /// together. Every list retry surface funnels through here, so a failed or
    /// empty create-support probe is re-read alongside the page it belongs to.
    @MainActor
    static func refreshList(
        bridge: AppStateBridge,
        hostId: String?,
        refresh: () async -> Void
    ) async {
        guard let hostId else {
            await refresh()
            return
        }
        async let listRefresh: Void = refresh()
        async let supportRefresh: Void = SessionCreatePresentation.loadCreateSupport(
            bridge: bridge,
            hostId: hostId
        )
        _ = await (listRefresh, supportRefresh)
    }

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

/// Re-reads an unavailable create-support projection whenever the loaded
/// Host's Agent catalog changes (for example an Agent is enabled later or
/// comes back online), so Create follows the catalog without a relaunch.
struct SessionListCreateSupportReconcileModifier: ViewModifier {
    let bridge: AppStateBridge
    let hostId: String?

    func body(content: Content) -> some View {
        content.onChange(of: bridge.sessionAgents) { _, _ in
            guard let hostId, bridge.sessionHostId == hostId else { return }
            Task {
                await SessionCreatePresentation.loadCreateSupport(bridge: bridge, hostId: hostId)
            }
        }
    }
}
