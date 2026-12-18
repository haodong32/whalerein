// Host connectivity, session list, and session management helpers on
// AppStateBridge.
//
// Everything here reads Core's immutable projections. Rows, workspaces, Agent
// summaries, filters and pagination are owned by `SessionListStore`; this file
// only exposes them to SwiftUI and forwards user intents as `AppAction`s.

import Foundation
import WhaleReinMobile

/// One Multi-Agent filter chip derived from Core's Agent summaries.
struct SessionAgentChip: Identifiable, Equatable, Sendable {
    /// `agentId`, or `SessionAgentChip.allId` for the synthetic "All" chip.
    let id: String
    let title: String
    let isOnline: Bool
    let needsAttention: Bool
    let isSelected: Bool
    let isAll: Bool

    static let allId = "sessions.filter.all"
}

/// One Projects-mode section. Agent grouping exists only when Core reports a
/// Multi-Agent Host and no Agent filter is active.
struct SessionProjectSection: Identifiable, Equatable, Sendable {
    let id: String
    let agent: SessionListAgentSummary?
    let projects: [WorkspaceSummaryView]
}

@MainActor
extension AppStateBridge {
    // MARK: - Hosts & connectivity

    var hosts: [HostRow] { shell?.hosts ?? [] }

    func host(_ hostId: String) -> HostRow? {
        hosts.first { $0.hostId == hostId }
    }

    func loadHosts() async {
        guard hostsLoadStatus != .loading else { return }
        hostsLoadStatus = .loading
        do {
            try await dispatch(.refreshShell)
            refresh(.shell)
            hostsLoadError = nil
            hostsLoadStatus = .ready
        } catch {
            refresh(.shell)
            if hosts.isEmpty {
                hostsLoadError = error.appErrorCode
                hostsLoadStatus = .failed
            } else {
                hostsLoadStatus = .ready
            }
        }
    }

    func selectHost(_ hostId: String) {
        guard hosts.contains(where: { $0.hostId == hostId }) else { return }
        selectedHostId = hostId
    }

    /// Persist Core's default computer and re-project the shell.
    func selectDefaultHost(_ hostId: String) async {
        do {
            try await dispatch(.selectDefaultHost(hostId: hostId))
            refresh(.shell)
        } catch {
            lastErrorCode = (error as? FfiError)?.code ?? .internal
        }
    }

    func hasHostSnapshot(_ hostId: String) -> Bool {
        guard let host = host(hostId) else { return false }
        return host.connectionState != nil || host.connectionCode != nil
    }

    func hostStatus(for hostId: String) -> HostConnectionStatus {
        guard let host = host(hostId), let state = host.connectionState else { return .unknown }
        return HostConnectionStatus(state: state, code: host.connectionCode)
    }

    func hostStatus(for hostId: String, fallbackOnline: Bool) -> HostConnectionStatus {
        guard hasHostSnapshot(hostId) else {
            return fallbackOnline ? .connected : .offline
        }
        return hostStatus(for: hostId)
    }

    func startHostMonitor(hostIds: [String]) {
        hostMonitorGeneration &+= 1
        let generation = hostMonitorGeneration
        let previous = hostMonitorTask
        previous?.cancel()
        hostMonitorTask = Task { [weak self] in
            await previous?.value
            guard let self, !Task.isCancelled, self.hostMonitorGeneration == generation else { return }
            var started = false
            do {
                try await self.dispatch(.startHostMonitor(hostIds: hostIds))
                started = true
            } catch {
                started = false
            }
            guard !Task.isCancelled, self.hostMonitorGeneration == generation else { return }
            self.isHostMonitorActive = started
        }
    }

    func stopHostMonitor() {
        _ = enqueueStopHostMonitor()
    }

    /// Stop the Host monitor and wait for the ordered Core dispatch to settle.
    /// Background suspension awaits this so the probe and its connections are
    /// stopped before the bounded background assertion ends.
    func stopHostMonitorAndWait() async {
        await enqueueStopHostMonitor().value
    }

    @discardableResult
    private func enqueueStopHostMonitor() -> Task<Void, Never> {
        hostMonitorGeneration &+= 1
        let generation = hostMonitorGeneration
        let previous = hostMonitorTask
        previous?.cancel()
        let task = Task { [weak self] in
            await previous?.value
            guard let self, !Task.isCancelled, self.hostMonitorGeneration == generation else { return }
            try? await self.dispatch(.stopHostMonitor)
            guard !Task.isCancelled, self.hostMonitorGeneration == generation else { return }
            self.isHostMonitorActive = false
        }
        hostMonitorTask = task
        return task
    }

    // MARK: - Session list projection

    var sessionHostId: String { sessionList?.hostId ?? "" }
    var sessionRows: [SessionRow] { sessionList?.rows ?? [] }
    var sessionWorkspaces: [WorkspaceSummaryView] { sessionList?.workspaces ?? [] }
    var sessionAgents: [SessionListAgentSummary] { sessionList?.agents ?? [] }
    var isMultiAgent: Bool { sessionList?.isMultiAgent ?? false }
    var agentFilter: String? { sessionList?.agentFilter }
    var cwdFilter: String? { sessionList?.cwdFilter }
    var displayState: SessionListDisplayState { sessionList?.displayState ?? .loading }
    var showsArchived: Bool { sessionList?.showsArchived ?? false }
    var archivedCount: UInt32 { sessionList?.archivedCount ?? 0 }
    var hasMoreSessions: Bool { sessionList?.hasMore ?? false }
    var isLoadingMoreSessions: Bool { sessionList?.loadingMore ?? false }
    var sessionQuery: String { sessionList?.query ?? "" }

    /// Multi-Agent filter chips; empty on single-Agent Hosts.
    var sessionAgentChips: [SessionAgentChip] {
        Self.agentChips(
            agents: sessionAgents,
            agentFilter: agentFilter,
            isMultiAgent: isMultiAgent,
            allTitle: L10nKey.sessionsFilterAll.string
        )
    }

    /// Core-projected default parent directory for creating a new session.
    var suggestedCreateCwd: String {
        sessionList?.suggestedCreateCwd ?? "/"
    }

    /// Core-projected folder name for one session. Views never parse `cwd`.
    func workspaceName(forSessionId id: String) -> String? {
        sessionRows.first { $0.sessionId == id }?.workspaceName
    }

    /// Recent projects offered by the create sheet, with the selected Agent's
    /// workspaces first. Core owns names, ordering and path normalization.
    func recentWorkspaces(prioritizing agentId: String?, limit: Int = 8) -> [WorkspaceSummaryView] {
        let ordered: [WorkspaceSummaryView]
        if let agentId {
            ordered = sessionWorkspaces.filter { $0.instanceId == agentId }
                + sessionWorkspaces.filter { $0.instanceId != agentId }
        } else {
            ordered = sessionWorkspaces
        }
        var seen = Set<String>()
        var result: [WorkspaceSummaryView] = []
        for workspace in ordered where seen.insert(workspace.cwd).inserted {
            result.append(workspace)
            if result.count == limit { break }
        }
        return result
    }

    func loadSessions(hostId: String) async {
        try? await dispatch(.loadSessions(hostId: hostId))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func loadMoreSessions() async {
        guard let list = sessionList, list.hasMore, !list.loadingMore, !list.hostId.isEmpty else {
            return
        }
        try? await dispatch(.loadMoreSessions(hostId: list.hostId))
        refresh(.sessionList)
    }

    func setSessionAgentFilter(_ agentId: String?) async {
        let hostId = sessionHostId
        guard !hostId.isEmpty else { return }
        let normalized = agentId?.isEmpty == true ? nil : agentId
        guard normalized != sessionList?.agentFilter else { return }
        try? await dispatch(.setSessionAgentFilter(hostId: hostId, agentId: normalized))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func setSessionWorkspaceFilter(_ cwd: String?) async {
        let hostId = sessionHostId
        guard !hostId.isEmpty else { return }
        let normalized = cwd?.isEmpty == true ? nil : cwd
        guard normalized != sessionList?.cwdFilter else { return }
        try? await dispatch(.setSessionWorkspaceFilter(hostId: hostId, cwd: normalized))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func setShowsArchived(_ shows: Bool) {
        Task { [weak self] in
            guard let self else { return }
            try? await self.dispatch(.setShowsArchived(showsArchived: shows))
            self.refresh(.sessionList)
            await self.refreshHiddenOpenSessionDetails()
        }
    }

    func searchSessions(_ query: String) async {
        try? await dispatch(.searchSessions(query: query))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    /// Title for the open conversation from Core's authoritative projections:
    /// the visible switcher row first, then a loaded detail read and Core's
    /// persisted last-session title. A filtered-out open row still has a Core
    /// title even though it is absent from `sessionRows`.
    func conversationTitle(hostId: String, sessionId: String) -> String? {
        if let row = sessionRows.first(where: {
            $0.hostId == hostId && $0.sessionId == sessionId
        }), let title = Self.nonEmptyTitle(row.title) {
            return title
        }
        if let detail = sessionManagement?.details,
           detail.hostId == hostId,
           detail.sessionId == sessionId,
           let title = Self.nonEmptyTitle(detail.title) {
            return title
        }
        if let last = shell?.lastSession,
           last.hostId == hostId,
           last.sessionId == sessionId,
           let title = Self.nonEmptyTitle(last.title) {
            return title
        }
        return nil
    }

    /// Best-effort refresh of the open conversation's detail projection when
    /// the loaded list hides its row. Core resolves the open row from its
    /// inventory; a detail read carries the source's current title into the
    /// management snapshot without surfacing a title-refresh failure.
    func refreshHiddenOpenSessionDetails() async {
        let hostId = openHostId
        let sessionId = openSessionId
        guard !hostId.isEmpty, !sessionId.isEmpty,
              sessionHostId == hostId,
              !sessionRows.contains(where: {
                  $0.hostId == hostId && $0.sessionId == sessionId
              })
        else { return }
        await dispatchQuietly(.loadSessionDetails(
            session: SessionRef(hostId: hostId, sessionId: sessionId)
        ))
        refresh(.sessionManagement)
    }

    private nonisolated static func nonEmptyTitle(_ title: String) -> String? {
        title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : title
    }

    /// Unified connection presentation for the session list surfaces.
    func sessionConnectionPresentation(hostId: String) -> ConnectionPresentation {
        guard let host = host(hostId) else { return .connecting }
        let snapshot = sessionHostId == hostId ? sessionList : nil
        return Self.connectionPresentation(
            status: hostStatus(for: hostId, fallbackOnline: host.online),
            agents: snapshot?.agents ?? [],
            showingCached: snapshot?.showingCached ?? false
        )
    }

    // MARK: - Session management

    func canCreateSession(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.canCreate
    }

    func createSupportKnown(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId || mgmt.hostId == hostId else {
            return false
        }
        return mgmt.createSupportedKnown
    }

    func agents(for hostId: String) -> [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId else { return [] }
        return mgmt.agents
    }

    func loadCreateSupport(hostId: String) async {
        try? await dispatch(.loadSessionCreateSupport(hostId: hostId))
        try? await dispatch(.loadSessionCreateAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionAgents(hostId: String) async {
        try? await dispatch(.loadSessionAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionDetails(hostId: String, sessionId: String) async {
        try? await dispatch(.loadSessionDetails(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }

    func loadSessionModel(
        hostId: String,
        sessionId: String,
        includeCatalog: Bool = true,
        forceCatalog: Bool = false
    ) async {
        let key = "\(hostId)/\(sessionId)/\(includeCatalog)/\(forceCatalog)"
        guard inFlightModelLoadKey != key else { return }
        inFlightModelLoadKey = key
        defer {
            if inFlightModelLoadKey == key {
                inFlightModelLoadKey = nil
            }
        }
        let ref = SessionRef(hostId: hostId, sessionId: sessionId)
        let needsCatalog = forceCatalog
            || sessionManagement?.catalog == nil
            || sessionManagement?.hostId != hostId
            || sessionManagement?.session?.sessionId != sessionId
            || sessionManagement?.picker?.stale == true
        if includeCatalog, needsCatalog {
            try? await dispatch(.loadSessionModelCatalog(session: ref))
        }
        try? await dispatch(.loadSessionModel(session: ref))
        refresh(.sessionManagement)
    }

    func selectModel(
        hostId: String,
        sessionId: String,
        provider: String,
        model: String,
        effort: String?
    ) async {
        try? await dispatch(.selectModelAt(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            provider: provider,
            model: model,
            effort: effort
        ))
        refresh(.sessionManagement)
    }

    @discardableResult
    func createSession(hostId: String, request: SessionCreateRequest) async -> String? {
        do {
            try await dispatch(.createSession(hostId: hostId, request: request))
            refresh(.sessionManagement)
            return sessionManagement?.create.sessionId
        } catch {
            refresh(.sessionManagement)
            lastErrorCode = (error as? FfiError)?.code ?? .internal
            return nil
        }
    }

    func forkSession(hostId: String, sessionId: String) async {
        try? await dispatch(.forkSessionAt(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        refresh(.sessionManagement)
    }
}

// MARK: - Pure presentation composition

extension AppStateBridge {
    /// Multi-Agent chips: `[All] [Agent…]` with online dots and amber attention.
    nonisolated static func agentChips(
        agents: [SessionListAgentSummary],
        agentFilter: String?,
        isMultiAgent: Bool,
        allTitle: String
    ) -> [SessionAgentChip] {
        guard isMultiAgent, !agents.isEmpty else { return [] }
        let all = SessionAgentChip(
            id: SessionAgentChip.allId,
            title: allTitle,
            isOnline: agents.contains(where: \.isOnline),
            needsAttention: false,
            isSelected: agentFilter == nil,
            isAll: true
        )
        let chips = agents.map { agent in
            SessionAgentChip(
                id: agent.agentId,
                title: agent.name,
                isOnline: agent.isOnline,
                needsAttention: agentFilter != agent.agentId && agent.needsConfirmationCount > 0,
                isSelected: agentFilter == agent.agentId,
                isAll: false
            )
        }
        return [all] + chips
    }

    /// Projects-mode sections. Agent grouping is only shown for a Multi-Agent
    /// Host with no active Agent filter; otherwise Core's workspace order is
    /// preserved as one flat section.
    nonisolated static func projectSections(
        workspaces: [WorkspaceSummaryView],
        agents: [SessionListAgentSummary],
        isMultiAgent: Bool,
        agentFilter: String?
    ) -> [SessionProjectSection] {
        guard isMultiAgent, agentFilter == nil, !agents.isEmpty else {
            return [SessionProjectSection(id: "projects.all", agent: nil, projects: workspaces)]
        }
        var sections = agents.compactMap { agent -> SessionProjectSection? in
            let projects = workspaces.filter { $0.instanceId == agent.agentId }
            guard !projects.isEmpty else { return nil }
            return SessionProjectSection(id: agent.agentId, agent: agent, projects: projects)
        }
        let known = Set(agents.map(\.agentId))
        let remaining = workspaces.filter { !known.contains($0.instanceId) }
        if !remaining.isEmpty {
            sections.append(SessionProjectSection(id: "projects.other", agent: nil, projects: remaining))
        }
        return sections
    }

    /// Rows for the pinned active section, in Core's order.
    nonisolated static func pinnedRows(_ rows: [SessionRow]) -> [SessionRow] {
        rows.filter { $0.status == .needsConfirmation || $0.status == .running }
    }

    /// Rows for Recent mode: everything Core returned except the pinned active
    /// section, so every session renders once.
    nonisolated static func recentRows(_ rows: [SessionRow]) -> [SessionRow] {
        let pinned = Set(pinnedRows(rows).map(\.sessionId))
        return rows.filter { !pinned.contains($0.sessionId) }
    }

    /// Project one Host and its Agent summaries into the shared presentation.
    nonisolated static func connectionPresentation(
        status: HostConnectionStatus,
        agents: [SessionListAgentSummary],
        showingCached: Bool
    ) -> ConnectionPresentation {
        let online = agents.filter(\.isOnline).count
        if status.isOnline, !agents.isEmpty, online == 0 {
            let name = agents.count == 1 ? agents.first?.name : nil
            return .agentOffline(name: name)
        }
        return ConnectionPresentation.host(
            status,
            agentCount: online,
            showingCached: showingCached
        )
    }
}
