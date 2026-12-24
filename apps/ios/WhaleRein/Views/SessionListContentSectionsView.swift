// Content sections of the Recent list and Projects mode: the inline refresh
// error, the pinned/recent sessions, pagination and the project drill-down
// sections.
//
// Rows render Core's single row source; this view never re-groups, re-pins or
// re-orders them in Swift.

import SwiftUI
import WhaleReinMobile

/// The list content shown once Core's Host and list surfaces are ready.
struct SessionListContentSectionsView: View {
    let bridge: AppStateBridge
    let displayState: SessionListDisplayState
    let isSearching: Bool
    let viewMode: SessionListView.ViewMode
    let activeSessions: [SessionRow]
    let recentSessions: [SessionRow]
    /// Row subtitle shape: on for a Multi-Agent Host with no active Agent filter.
    let multiAgent: Bool
    @Binding var selectedId: String?
    @Binding var activeProjectScopeCwd: String?
    @Binding var createContext: SessionCreateContext?
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onRefresh: () -> Void

    @ViewBuilder
    var body: some View {
        if displayState == .content {
            if let error = AppStateBridge.inlineSessionListError(bridge.sessionList) {
                Section {
                    SessionListInlineErrorRow(code: error.code, onRetry: onRefresh)
                }
            }
            if isSearching || viewMode == .recent {
                if !activeSessions.isEmpty {
                    Section {
                        ForEach(activeSessions) { session in
                            sessionRow(session)
                        }
                    } header: {
                        SessionListSectionHeader(key: L10n.sessionsPinnedActive)
                    }
                }
                if !recentSessions.isEmpty {
                    Section {
                        ForEach(recentSessions) { session in
                            sessionRow(session)
                        }
                    } header: {
                        if !isSearching, !activeSessions.isEmpty {
                            SessionListSectionHeader(key: L10n.sessionsRecentTitle)
                        }
                    }
                }
                if bridge.hasMoreSessions {
                    SessionListPaginationFooter(
                        isLoading: bridge.isLoadingMoreSessions,
                        onLoadMore: { Task { await bridge.loadMoreSessions() } }
                    )
                }
            } else {
                projectSections
            }
        }
    }

    private func sessionRow(_ session: SessionRow) -> some View {
        SessionNavigationRow(
            row: session,
            multiAgent: multiAgent,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork
        )
    }

    private var projectSections: some View {
        ProjectSectionsView(
            sections: bridge.sessionProjectSections,
            bridge: bridge,
            selectedId: $selectedId,
            activeProjectScopeCwd: $activeProjectScopeCwd,
            hostId: bridge.sessionHostId,
            canCreateEmpty: bridge.canCreateSession(hostId: bridge.sessionHostId)
                && bridge.hostStatus(
                    for: bridge.sessionHostId,
                    fallbackOnline: bridge.host(bridge.sessionHostId)?.online ?? false
                ).isOnline,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork,
            onCreate: { project in
                createContext = SessionCreateContext(
                    hostId: bridge.sessionHostId,
                    agentId: project.instanceId,
                    cwd: project.cwd
                )
            },
            onCreateEmpty: {
                createContext = SessionCreateContext(
                    hostId: bridge.sessionHostId,
                    agentId: nil,
                    cwd: nil
                )
            }
        )
    }
}

/// Inline retry row for a failed refresh that still has rows on screen. The
/// empty states must not claim "no matches" while this error is pending.
struct SessionListInlineErrorRow: View {
    let code: ErrorCode
    let onRetry: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Label(
                code.errorKey.key,
                systemImage: "exclamationmark.triangle"
            )
            .font(.footnote)
            .foregroundStyle(.red)
            Spacer(minLength: 8)
            Button(L10n.commonRetry.key) {
                onRetry()
            }
            .font(.footnote)
        }
        .accessibilityIdentifier("sessions.inlineError")
    }
}

/// Shared uppercase-free section header for the pinned and recent groups.
struct SessionListSectionHeader: View {
    let key: L10nKey

    var body: some View {
        Text(key.key)
            .font(.footnote.weight(.semibold))
            .foregroundStyle(.secondary)
            .textCase(nil)
    }
}

/// Bottom-of-page trigger that asks Core for the next session page.
struct SessionListPaginationFooter: View {
    let isLoading: Bool
    let onLoadMore: () -> Void

    var body: some View {
        HStack {
            Spacer()
            if isLoading {
                ProgressView()
                    .controlSize(.small)
            } else {
                Color.clear
                    .frame(width: 1, height: 1)
            }
            Spacer()
        }
        .listRowBackground(Color.clear)
        .accessibilityIdentifier("sessions.loadMore")
        .onAppear {
            onLoadMore()
        }
    }
}
