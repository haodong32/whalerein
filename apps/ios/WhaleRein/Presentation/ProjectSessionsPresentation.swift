// Presentation states and pure overlay decisions for the project drill-down,
// split out of `ProjectSessionsView.swift` to stay inside the view-size
// budget.

import SwiftUI
import WhaleReinMobile

enum ProjectHostScope: Equatable {
    /// Core's list is scoped to this project's Host.
    case current
    /// Core has not scoped a list yet; the first load is in flight.
    case awaitingLoad
    /// Another Host owns the list (switcher or deep link). The bound `hostId`
    /// will not load by itself, so the spinner must become an explicit state.
    case stale
}

/// Where the project drill-down overlay should come from.
enum ProjectSessionsOverlay: Equatable {
    case content
    case loading
    case failed
    /// Core is scoped to another Host; this screen cannot show its project.
    case stale
    /// Confirmed empty for this project.
    case projectEmpty
    /// No rows match the active Agent/filter scope.
    case filteredEmpty
    /// The Host has sessions here but every Agent is disabled in Hub.
    case noEnabledAgents
    /// Only archived sessions exist and archived rows are hidden.
    case archivedOnly
}

extension ProjectSessionsView {
    /// Whether the drill-down exposes its own archived-visibility toggle. The
    /// pushed screen covers the root list, so revealing archived rows here
    /// needs a matching hide affordance; the count is the filtered pre-archive
    /// count Core projects for this project scope.
    nonisolated static func showsArchivedControl(
        archivedCount: UInt32,
        showsArchived: Bool
    ) -> Bool {
        showsArchived || archivedCount > 0
    }

    /// Compare Core's list Host with this drill-down's fixed Host. An unscoped
    /// list is still loading only while the bound Host still exists; once that
    /// Host is gone the list will never scope to it, so it is stale (retry or
    /// back) rather than an endless spinner.
    nonisolated static func hostScope(
        listHostId: String,
        projectHostId: String,
        hostExists: Bool
    ) -> ProjectHostScope {
        if listHostId == projectHostId { return .current }
        return listHostId.isEmpty && hostExists ? .awaitingLoad : .stale
    }

    /// Pure overlay decision for the drill-down: a stale Host scope and the
    /// inline refresh error both take precedence over empty-state copy.
    nonisolated static func overlayState(
        hostScope: ProjectHostScope,
        displayState: SessionListDisplayState,
        emptyReason: SessionListEmptyReason?,
        visibleRowCount: Int,
        filterActive: Bool,
        hasInlineError: Bool
    ) -> ProjectSessionsOverlay {
        if hostScope == .stale { return .stale }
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
                return .filteredEmpty
            case .noEnabledAgents:
                return .noEnabledAgents
            case nil:
                return .projectEmpty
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
                return .filteredEmpty
            case .noEnabledAgents:
                return .noEnabledAgents
            case nil:
                return filterActive ? .filteredEmpty : .content
            }
        }
    }
}
