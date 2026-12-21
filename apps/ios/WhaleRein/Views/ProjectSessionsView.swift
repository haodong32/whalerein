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
                            L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key,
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
        case .archivedOnly:
            archivedOnlyState
        }
    }

    private var projectEmptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsProjectEmpty.key, systemImage: "folder")
        } description: {
            Text(verbatim: project.cwd)
        } actions: {
            Button(L10nKey.commonRetry.key) { Task { await reload() } }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.empty")
    }

    /// The app switched to another computer while this fixed-Host drill-down
    /// stayed on screen. Retry re-scopes Core to this project's Host instead of
    /// spinning forever; the navigation bar still offers Back.
    private var staleScopeState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsProjectStale.key, systemImage: "desktopcomputer")
        } description: {
            Text(verbatim: project.cwd)
        } actions: {
            Button(L10n.commonRetry.key) { Task { await activate() } }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("project.stale.retry")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.stale")
    }

    private var filteredEmptyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsFilteredEmpty.key, systemImage: "line.3.horizontal.decrease.circle")
        } actions: {
            Button(L10nKey.sessionsClearFilters.key) {
                Task {
                    await bridge.setSessionAgentFilter(nil)
                    await bridge.setSessionWorkspaceFilter(project.cwd)
                }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("project.clearFilters")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.filteredEmpty")
    }

    /// Every matching session is archived and archived rows are hidden.
    private var archivedOnlyState: some View {
        ContentUnavailableView {
            Label(L10nKey.sessionsArchivedOnly.key, systemImage: "archivebox")
        } actions: {
            Button(L10nKey.sessionsShowArchived.key) {
                bridge.setShowsArchived(true)
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("project.archivedOnly.showArchived")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.archivedOnly")
    }

    private var failureState: some View {
        let code = bridge.sessionList?.error
            .map { AppStateBridge.appErrorCode($0.code) } ?? .internalError
        return ContentUnavailableView {
            Label(L10nKey.commonError.key, systemImage: "exclamationmark.triangle")
        } description: {
            Text(L10nKey.errorKey(for: code).key)
        } actions: {
            Button(L10n.commonRetry.key) { Task { await reload() } }
                .buttonStyle(.borderedProminent)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("project.failed")
    }

    /// Apply this project's Core scope. Popping the screen cancels the task, so
    /// the scope must never be dispatched after the drill-down is gone — the
    /// root list would stay filtered with no project screen to explain it.
    private func activate() async {
        guard !hostId.isEmpty else { return }
        activeProjectScopeCwd = project.cwd
        if bridge.sessionHostId != hostId {
            await bridge.loadSessions(hostId: hostId)
            guard !Task.isCancelled, bridge.sessionHostId == hostId else { return }
        }
        // Cancellation can arrive while the load above was in flight, or
        // between activation and this dispatch when the Host was already
        // current. Check immediately before mutating Core's root filter.
        guard !Task.isCancelled else { return }
        // The Core action reloads page 1 when the filter actually changes.
        await bridge.setSessionWorkspaceFilter(project.cwd)
    }

    /// Hand the root list back to the unfiltered view when this drill-down is
    /// left; the root clears the scope once this marker is gone.
    private func releaseProjectScope() {
        guard activeProjectScopeCwd == project.cwd else { return }
        activeProjectScopeCwd = nil
    }

    private func reload() async {
        if bridge.cwdFilter == project.cwd {
            await bridge.loadSessions(hostId: hostId)
        } else {
            await activate()
        }
    }
}
