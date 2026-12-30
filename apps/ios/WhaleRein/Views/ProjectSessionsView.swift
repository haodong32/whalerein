// Second-level Projects drill-down: one Core workspace filter and its sessions.
//
// The workspace list, filtering, ordering and pagination stay in Core; this view
// applies one `cwd` scope and renders the rows. The list root clears the scope
// when it regains focus, so pushing a conversation never drops the filter.

import SwiftUI
import WhaleReinMobile

/// Which Host owns Core's session list relative to this fixed-Host drill-down.
struct ProjectSessionsView: View {
    let hostId: String
    let project: WorkspaceSummaryView
    let agentName: String?
    let bridge: AppStateBridge
    @Binding var selectedId: String?
    /// Workspace scope this drill-down owns; the root list uses it to clear a
    /// late scope dispatched after this screen popped.
    @Binding var activeProjectScopeCwd: String?
    let onSelect: (SessionRow) -> Void
    let onDetails: (SessionRow) -> Void
    let onFork: (SessionRow) -> Void
    let onCreate: () -> Void

    var body: some View {
        List(selection: $selectedId) {
            if overlay == .content,
               let error = AppStateBridge.inlineSessionListError(bridge.sessionList) {
                Section {
                    HStack(spacing: 10) {
                        Label(
                            error.code.errorKey.key,
                            systemImage: "exclamationmark.triangle"
                        )
                        .font(.footnote)
                        .foregroundStyle(.red)
                        Spacer(minLength: 8)
                        Button(L10n.commonRetry.key) {
                            Task { await reload() }
                        }
                        .font(.footnote)
                    }
                    .accessibilityIdentifier("project.inlineError")
                }
            }
            if overlay == .content, !bridge.sessionRows.isEmpty {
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
            // The drill-down covers the root list, so it owns the archive
            // visibility control for the project scope. Without it, revealing
            // archived rows here would have no way to hide them again.
            if overlay == .content,
               Self.showsArchivedControl(archivedCount: bridge.archivedCount, showsArchived: bridge.showsArchived) {
                archivedToggle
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
                    Image(systemName: "square.and.pencil")
                }
                .disabled(!bridge.canCreateSession(hostId: hostId))
                .accessibilityLabel(Text(L10nKey.sessionsCreateTitle.key))
                .accessibilityIdentifier("project.create")
            }
        }
        .task { await activate() }
        .onDisappear { releaseProjectScope() }
    }

    private var subtitle: String? {
        if let agentName, !agentName.isEmpty {
            return "\(project.cwd) · \(agentName)"
        }
        return project.cwd
    }

    private var effectiveDisplayState: SessionListDisplayState {
        AppStateBridge.sessionListDisplayState(bridge.sessionList, forHostId: hostId)
    }

    private var hostScope: ProjectHostScope {
        Self.hostScope(
            listHostId: bridge.sessionList?.hostId ?? "",
            projectHostId: hostId,
            hostExists: bridge.host(hostId) != nil
        )
    }

    private var overlay: ProjectSessionsOverlay {
        Self.overlayState(
            hostScope: hostScope,
            displayState: effectiveDisplayState,
            emptyReason: bridge.sessionList?.emptyReason,
            visibleRowCount: bridge.sessionRows.count,
            filterActive: bridge.agentFilter != nil || bridge.cwdFilter != nil,
            hasInlineError: AppStateBridge.inlineSessionListError(bridge.sessionList) != nil
        )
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

    private var archivedToggle: some View {
        Section {
            Button {
                bridge.setShowsArchived(!bridge.showsArchived)
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "archivebox").font(.footnote)
                    Text(bridge.showsArchived ? L10nKey.sessionsHideArchived.key : L10nKey.sessionsShowArchived.key)
                        .font(.footnote)
                    Text(verbatim: "(\(bridge.archivedCount))")
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                    Image(systemName: bridge.showsArchived ? "chevron.up" : "chevron.down")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.tertiary)
                }
                .foregroundStyle(.secondary)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: 4, leading: 4, bottom: 4, trailing: 4))
            .accessibilityIdentifier("project.archivedToggle")
        }
    }

    @ViewBuilder
    private var stateOverlay: some View {
        switch overlay {
        case .content:
            EmptyView()
        case .loading:
            ProgressView(L10nKey.sessionsLoading.key)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("project.loading")
        case .failed:
            failureState
        case .stale:
            staleScopeState
        case .projectEmpty:
            projectEmptyState
        case .filteredEmpty:
            filteredEmptyState
        case .noEnabledAgents:
            noEnabledAgentsState
        case .archivedOnly:
            archivedOnlyState
        }
    }

    private var noEnabledAgentsState: some View {
        ContentUnavailableView {
            Label { Text(L10nKey.sessionsNoAgentsTitle.key) } icon: { WhaleReinMarkView(size: 48) }
        } description: {
            Text(L10nKey.sessionsNoAgentsDetail.key)
        } actions: {
            Button(L10n.commonRetry.key) { Task { await reload() } }.buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.noEnabledAgents")
    }

    private var projectEmptyState: some View {
        overlayCard(id: "project.empty", title: L10nKey.sessionsProjectEmpty.key, systemImage: "folder", description: Text(verbatim: project.cwd)) {
            Button(L10nKey.commonRetry.key) { Task { await reload() } }.buttonStyle(.borderedProminent)
        }
    }

    private func overlayCard<Actions: View>(
        id: String,
        title: LocalizedStringKey,
        systemImage: String,
        description: Text? = nil,
        @ViewBuilder actions: () -> Actions
    ) -> some View {
        ContentUnavailableView {
            Label(title, systemImage: systemImage)
        } description: {
            if let description { description }
        } actions: {
            actions()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier(id)
    }

    private var staleScopeState: some View {
        overlayCard(id: "project.stale", title: L10nKey.sessionsProjectStale.key, systemImage: "desktopcomputer", description: Text(verbatim: project.cwd)) {
            Button(L10n.commonRetry.key) { Task { await activate() } }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("project.stale.retry")
        }
    }

    private var filteredEmptyState: some View {
        overlayCard(id: "project.filteredEmpty", title: L10nKey.sessionsFilteredEmpty.key, systemImage: "line.3.horizontal.decrease.circle") {
            Button(L10nKey.sessionsClearFilters.key) {
                Task {
                    await bridge.setSessionAgentFilter(nil)
                    await bridge.setSessionWorkspaceFilter(project.cwd)
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("project.clearFilters")
        }
    }

    private var archivedOnlyState: some View {
        overlayCard(id: "project.archivedOnly", title: L10nKey.sessionsArchivedOnly.key, systemImage: "archivebox") {
            Button(L10nKey.sessionsShowArchived.key) { bridge.setShowsArchived(true) }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("project.archivedOnly.showArchived")
        }
    }

    private var failureState: some View {
        let code = bridge.sessionList?.error.map { $0.code } ?? .internal
        return overlayCard(id: "project.failed", title: L10nKey.commonError.key, systemImage: "exclamationmark.triangle", description: Text(L10nKey.errorKey(for: code).key)) {
            Button(L10n.commonRetry.key) { Task { await reload() } }.buttonStyle(.borderedProminent)
        }
    }

    /// Apply this project's Core scope. One `LoadSessionsFor` sets the workspace
    /// filter and requests page one in the same transition, so the drill-down no
    /// longer loads an unfiltered page and immediately reloads filtered. Popping
    /// the screen cancels the task, so the scope must never be dispatched after
    /// the drill-down is gone — the root list would stay filtered with no project
    /// screen to explain it.
    private func activate() async {
        guard !hostId.isEmpty else { return }
        activeProjectScopeCwd = project.cwd
        guard !Task.isCancelled else { return }
        await bridge.loadSessionsFor(hostId: hostId, cwd: project.cwd)
    }

    /// Hand the root list back to the unfiltered view when this drill-down is
    /// left; the root clears the scope once this marker is gone.
    private func releaseProjectScope() {
        guard activeProjectScopeCwd == project.cwd else { return }
        activeProjectScopeCwd = nil
    }

    private func reload() async {
        if bridge.cwdFilter == project.cwd {
            await bridge.loadSessionsFor(hostId: hostId, cwd: project.cwd)
        } else {
            await activate()
        }
    }
}
