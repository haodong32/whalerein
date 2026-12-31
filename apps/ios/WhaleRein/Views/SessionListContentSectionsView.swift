// Content sections of the unified session list: inline refresh error, matching
// projects strip during search, pinned/recent sessions, and pagination.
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
    let searchText: String
    let activeSessions: [SessionRow]
    let recentSessions: [SessionRow]
    /// Row subtitle shape: on for a Multi-Agent Host with no active Agent filter.
    let multiAgent: Bool
    let hidesWorkspaceName: Bool
    let onSelectWorkspaceFromSearch: (String) -> Void
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onRefresh: () -> Void

    @Environment(\.dismissSearch) private var dismissSearch

    @ViewBuilder
    var body: some View {
        if isSearching, !matchingWorkspaces.isEmpty,
           displayState == .content || displayState == .empty {
            matchingProjectsSection
        }
        if displayState == .content {
            if let error = AppStateBridge.inlineSessionListError(bridge.sessionList) {
                Section {
                    SessionListInlineErrorRow(code: error.code, onRetry: onRefresh)
                }
            }
            if !activeSessions.isEmpty {
                Section {
                    ForEach(activeSessions) { session in
                        sessionRow(session)
                    }
                } header: {
                    SessionListSectionHeader(
                        key: L10n.sessionsPinnedActive,
                        count: activeSessions.count
                    )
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
        }
    }

    private var matchingWorkspaces: [WorkspaceSummaryView] {
        WorkspaceAppearance.matching(bridge.sessionWorkspaces, query: searchText, limit: 6)
    }

    private var matchingProjectsSection: some View {
        Section {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(matchingWorkspaces, id: \.cwd) { workspace in
                        let countLabel = String.localizedStringWithFormat(
                            NSLocalizedString(L10nKey.sessionsProjectCount.rawValue, comment: ""),
                            Int64(workspace.sessionCount)
                        )
                        Button {
                            dismissSearch()
                            onSelectWorkspaceFromSearch(workspace.cwd)
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: "folder")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .accessibilityHidden(true)
                                Text(verbatim: workspace.name)
                                    .font(.subheadline.weight(.medium))
                                    .foregroundStyle(.primary)
                                    .lineLimit(1)
                                Text(verbatim: "\(workspace.sessionCount)")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                    .accessibilityHidden(true)
                            }
                            .padding(.horizontal, 11)
                            .padding(.vertical, 7)
                            .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 12, style: .continuous)
                                    .strokeBorder(Color(.separator).opacity(0.45), lineWidth: 0.5)
                            )
                        }
                        .buttonStyle(.plain)
                        .accessibilityValue(Text(verbatim: countLabel))
                        .accessibilityIdentifier("sessions.search.workspace.\(workspace.cwd)")
                    }
                }
                .padding(.vertical, 2)
            }
            .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
            .listRowBackground(Color.clear)
        } header: {
            Text(L10n.sessionsSearchMatchingProjects.key)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(nil)
        }
    }

    private func sessionRow(_ session: SessionRow) -> some View {
        SessionNavigationRow(
            row: session,
            multiAgent: multiAgent,
            showsWorkspaceName: !hidesWorkspaceName,
            onSelect: onSelect,
            onDetails: onDetails,
            onFork: onFork
        )
    }
}

/// Inline retry row for a failed refresh that still has rows on screen.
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
    var count: Int? = nil

    var body: some View {
        HStack(spacing: 4) {
            Text(key.key)
            if let count {
                Text(verbatim: "· \(count)")
                    .monospacedDigit()
            }
        }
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
                    .accessibilityLabel(Text(L10nKey.sessionsLoading.key))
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

struct SessionCreateContext: Identifiable {
    let hostId: String
    /// Explicit project/workspace folder context from a project pill or sheet.
    var agentId: String? = nil
    var cwd: String? = nil
    var id: String { "\(hostId)/\(agentId ?? "")/\(cwd ?? "")" }
}
