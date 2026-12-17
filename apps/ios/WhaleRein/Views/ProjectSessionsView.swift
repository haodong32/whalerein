// Second-level Projects drill-down: one Core workspace filter and its sessions.
//
// The workspace list, filtering, ordering and pagination stay in Core; this view
// applies one `cwd` scope and renders the rows. The list root clears the scope
// when it regains focus, so pushing a conversation never drops the filter.

import SwiftUI
import WhaleReinMobile

struct ProjectSessionsView: View {
    let hostId: String
    let project: WorkspaceSummaryView
    let agentName: String?
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: () -> Void

    var body: some View {
        List(selection: $selectedId) {
            if bridge.displayState == .content, !bridge.sessionRows.isEmpty {
                Section {
                    ForEach(bridge.sessionRows) { session in
                        SessionNavigationRow(
                            row: session,
                            multiAgent: bridge.isMultiAgent,
                            showsContext: false,
                            onSelect: onSelect,
                            onDetails: onDetails,
                            onFork: onFork
                        )
                    }
                }
                if bridge.hasMoreSessions {
                    paginationFooter
                }
            }
        }
        .listStyle(.insetGrouped)
        .listSectionSpacing(.compact)
        .overlay { stateOverlay }
        .refreshable { await reload() }
        .navigationTitle(project.name)
        .inlineNavigationTitle()
        .navigationSubtitleIfPresent(subtitle)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button(action: onCreate) {
                    Image(systemName: "plus")
                }
                .disabled(!bridge.canCreateSession(hostId: hostId))
                .accessibilityLabel(Text(L10nKey.sessionsCreateTitle.key))
                .accessibilityIdentifier("project.create")
            }
        }
        .task { await activate() }
    }

    private var subtitle: String? {
        if let agentName, !agentName.isEmpty {
            return "\(project.cwd) · \(agentName)"
        }
        return project.cwd
    }

    private var paginationFooter: some View {
        HStack {
            Spacer()
            if bridge.isLoadingMoreSessions {
                ProgressView()
                    .controlSize(.small)
            } else {
                Color.clear.frame(width: 1, height: 1)
            }
            Spacer()
        }
        .listRowBackground(Color.clear)
        .accessibilityIdentifier("project.loadMore")
        .onAppear {
            Task { await bridge.loadMoreSessions() }
        }
    }

    @ViewBuilder
    private var stateOverlay: some View {
        switch bridge.displayState {
        case .loading:
            ProgressView(L10nKey.sessionsLoading.key)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("project.loading")
        case .failed:
            failureState
        case .empty:
            ContentUnavailableView {
                Label(L10nKey.sessionsProjectEmpty.key, systemImage: "folder")
            } description: {
                Text(verbatim: project.cwd)
            } actions: {
                Button(L10nKey.commonRetry.key) { Task { await reload() } }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityIdentifier("project.empty")
        case .content:
            EmptyView()
        }
    }

    private var failureState: some View {
        let code = bridge.sessionList?.error
            .map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
        return ContentUnavailableView {
            Label(L10nKey.commonError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10nKey.commonRetry.key) { Task { await reload() } }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.failed")
    }

    private func activate() async {
        guard !hostId.isEmpty else { return }
        if bridge.sessionHostId != hostId {
            await bridge.loadSessions(hostId: hostId)
        }
        // The Core action reloads page 1 when the filter actually changes.
        await bridge.setSessionWorkspaceFilter(project.cwd)
    }

    private func reload() async {
        if bridge.cwdFilter == project.cwd {
            await bridge.loadSessions(hostId: hostId)
        } else {
            await activate()
        }
    }
}
