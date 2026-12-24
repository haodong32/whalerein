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
        if let task = hostsLoadTask {
            await task.value
            return
        }
        hostsLoadError = nil
        hostsLoadStatus = .loading
        let task = Task { [weak self] in
            guard let self else { return }
            do {
                try await self.dispatch(.refreshShell)
                self.refresh(.shell)
                self.hostsLoadError = nil
                self.hostsLoadStatus = .ready
            } catch {
                self.refresh(.shell)
                self.hostsLoadError = error.appErrorCode
                if self.hosts.isEmpty {
                    self.hostsLoadStatus = .failed
                } else {
                    self.hostsLoadStatus = .ready
                }
            }
        }
        hostsLoadTask = task
        await task.value
        hostsLoadTask = nil
    }

    /// Persist Core's default computer and re-project the shell. Selection is
    /// coalesced by the bridge so only the newest user intent surfaces an error.
    @discardableResult
    func selectDefaultHost(_ hostId: String) async -> AppErrorCode? {
        switch await selectDefaultHostCoalesced(hostId) {
        case .success, .superseded:
            return nil
        case .failure(let code):
            return code
        }
    }

    func hasHostSnapshot(_ hostId: String) -> Bool {
        guard let host = host(hostId) else { return false }
        return host.connection != .neverOpened || host.connectionCode != nil
    }

    func hostStatus(for hostId: String) -> HostConnectionStatus {
        guard let host = host(hostId), host.connection != .neverOpened else { return .unknown }
        return HostConnectionStatus(connection: host.connection, code: host.connectionCode)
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
            await self.dispatchBestEffort(.stopHostMonitor)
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

    /// Default parent directory only when the list belongs to the target Host.
    func suggestedCreateCwd(for hostId: String) -> String {
        guard sessionHostId == hostId else { return "/" }
        return sessionList?.suggestedCreateCwd ?? "/"
    }

    /// Core-projected remembered Agent for a create sheet on this Host. `nil`
    /// means no usable memory or that the list belongs to another Host.
    func createAgentId(for hostId: String) -> String? {
        guard sessionHostId == hostId else { return nil }
        return sessionList?.createAgentId
    }

    /// Core-projected remembered cwd for a create sheet on this Host, with
    /// Core's recent-workspace suggestion as the fallback.
    func createCwd(for hostId: String) -> String? {
        guard sessionHostId == hostId else { return nil }
        return sessionList?.createCwd
    }

    /// Whether this Host's last confirmed create explicitly used the Agent's
    /// default directory, which is distinct from having no remembered choice.
    func createCwdExplicitDefault(for hostId: String) -> Bool {
        guard sessionHostId == hostId else { return false }
        return sessionList?.createCwdExplicitDefault ?? false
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

    /// Recent folders for a create target are Host-scoped; never show another
    /// Host's workspaces while its list is the one currently loaded.
    func recentWorkspaces(
        for hostId: String,
        prioritizing agentId: String?,
        limit: Int = 8
    ) -> [WorkspaceSummaryView] {
        guard sessionHostId == hostId else { return [] }
        return recentWorkspaces(prioritizing: agentId, limit: limit)
    }

    func loadSessions(hostId: String) async {
        await dispatchBestEffort(.loadSessions(hostId: hostId))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    /// Scope the list to one workspace and request its first page in one
    /// transition. The project drill-down uses this instead of loading an
    /// unfiltered page and immediately reloading it filtered.
    func loadSessionsFor(hostId: String, cwd: String?) async {
        let normalized = cwd?.isEmpty == true ? nil : cwd
        await dispatchBestEffort(.loadSessionsFor(hostId: hostId, cwd: normalized))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func loadMoreSessions() async {
        guard let list = sessionList, list.hasMore, !list.loadingMore, !list.hostId.isEmpty else {
            return
        }
        await dispatchBestEffort(.loadMoreSessions(hostId: list.hostId))
        refresh(.sessionList)
    }

    func setSessionAgentFilter(_ agentId: String?) async {
        let hostId = sessionHostId
        guard !hostId.isEmpty else { return }
        let normalized = agentId?.isEmpty == true ? nil : agentId
        guard normalized != sessionList?.agentFilter else { return }
        await dispatchBestEffort(.setSessionAgentFilter(hostId: hostId, agentId: normalized))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func setSessionWorkspaceFilter(_ cwd: String?) async {
        let hostId = sessionHostId
        guard !hostId.isEmpty else { return }
        let normalized = cwd?.isEmpty == true ? nil : cwd
        guard normalized != sessionList?.cwdFilter else { return }
        await dispatchBestEffort(.setSessionWorkspaceFilter(hostId: hostId, cwd: normalized))
        refresh(.sessionList)
        await refreshHiddenOpenSessionDetails()
    }

    func setShowsArchived(_ shows: Bool) {
        Task { [weak self] in
            guard let self else { return }
            await self.dispatchBestEffort(.setShowsArchived(showsArchived: shows))
            self.refresh(.sessionList)
            await self.refreshHiddenOpenSessionDetails()
        }
    }

    func searchSessions(_ query: String) async {
        await dispatchBestEffort(.searchSessions(query: query))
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
        await dispatchBestEffort(.loadSessionDetails(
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
        return Self.sessionConnectionPresentation(
            hasHostSnapshot: hasHostSnapshot(hostId),
            rawStatus: hostStatus(for: hostId, fallbackOnline: host.online),
            snapshot: snapshot
        )
    }

    /// Derive the session-list connection badge from the Host's monitor status
    /// and the current session-list snapshot.
    ///
    /// Cached rows (`showingCached == true`) never carry a live Agent inventory,
    /// so we omit Agent counts until a live response arrives and show
    /// `.connecting` while initial handshake/sync is still in flight.
    nonisolated static func sessionConnectionPresentation(
        hasHostSnapshot: Bool,
        rawStatus: HostConnectionStatus,
        snapshot: SessionListSnapshot?
    ) -> ConnectionPresentation {
        let inventoryLoaded = snapshot.map {
            !$0.showingCached
                && ($0.displayState == .content || $0.displayState == .empty)
        } ?? false
        let hasFailed = snapshot?.displayState == .failed || snapshot?.error != nil
        let awaitingInitialSync: Bool = {
            guard rawStatus.isOnline, !hasFailed else { return false }
            if !hasHostSnapshot && !inventoryLoaded { return true }
            if snapshot?.showingCached == true { return true }
            return false
        }()
        return connectionPresentation(
            status: awaitingInitialSync ? .connecting : rawStatus,
            agents: inventoryLoaded ? (snapshot?.agents ?? []) : nil,
            showingCached: snapshot?.showingCached ?? false
        )
    }

    // MARK: - Session management

    func canCreateSession(hostId: String) -> Bool {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId else {
            return false
        }
        return mgmt.canCreate
    }

    func createSupportKnown(hostId: String) -> Bool {
        sessionManagement?.agentsHostId == hostId
    }

    /// Latest confirmed create/fork result, retained by Core across scope
    /// changes so a late completion is not reported as a failure.
    var retainedMutation: AppRetainedMutation? {
        sessionManagement?.retainedMutation
    }

    /// Details/model inspection projection for one exact session, independent
    /// of the active open-conversation scope.
    func inspection(for hostId: String, sessionId: String) -> AppSessionInspection? {
        guard let inspection = sessionManagement?.inspection,
              inspection.session.hostId == hostId,
              inspection.session.sessionId == sessionId
        else { return nil }
        return inspection
    }

    func agents(for hostId: String) -> [AppSessionAgent] {
        guard let mgmt = sessionManagement, mgmt.agentsHostId == hostId else { return [] }
        return mgmt.agents
    }

    /// Resolve one Agent display name only from the catalog loaded for the
    /// owning Host. A non-open session's details must never borrow an Agent
    /// name from whichever Host happens to be active in management.
    func agentName(forInstanceId instanceId: String, hostId: String) -> String? {
        guard !instanceId.isEmpty else { return nil }
        guard let name = agents(for: hostId)
            .first(where: { $0.agentId == instanceId })?.name,
            !name.isEmpty
        else { return nil }
        return name
    }

    func loadCreateSupport(hostId: String) async {
        await dispatchBestEffort(.loadSessionCreateAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionAgents(hostId: String) async {
        await dispatchBestEffort(.loadSessionAgents(hostId: hostId))
        refresh(.sessionManagement)
    }

    func loadSessionDetails(hostId: String, sessionId: String) async {
        await dispatchBestEffort(.loadSessionDetails(session: SessionRef(hostId: hostId, sessionId: sessionId)))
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
        let active = sessionManagement?.session?.hostId == hostId
            && sessionManagement?.session?.sessionId == sessionId
        let needsCatalog: Bool
        if active {
            needsCatalog = forceCatalog
                || sessionManagement?.catalog == nil
                || sessionManagement?.picker?.stale == true
        } else {
            let current = inspection(for: hostId, sessionId: sessionId)
            needsCatalog = forceCatalog
                || current?.catalog == nil
                || current?.picker?.stale == true
        }
        if includeCatalog, needsCatalog {
            async let catalogLoad: Void = dispatchBestEffort(.loadSessionModelCatalog(session: ref))
            async let modelLoad: Void = dispatchBestEffort(.loadSessionModel(session: ref))
            _ = await (catalogLoad, modelLoad)
        } else {
            await dispatchBestEffort(.loadSessionModel(session: ref))
        }
        refresh(.sessionManagement)
    }

    func selectModel(
        hostId: String,
        sessionId: String,
        provider: String,
        model: String,
        effort: String?
    ) async {
        await dispatchBestEffort(.selectModelAt(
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
            let management = sessionManagement
            if let sessionId = management?.create.sessionId, !sessionId.isEmpty {
                return sessionId
            }
            if let retained = Self.retainedSessionId(
                from: management,
                kind: "create",
                hostId: hostId
            ) {
                return retained
            }
            let failureCode = Self.createFailureCode(from: management)
            lastErrorCode = failureCode
            return nil
        } catch {
            refresh(.sessionManagement)
            lastErrorCode = (error as? FfiError)?.code ?? .internal
            return nil
        }
    }

    /// Fork a session and return the confirmed child id. When a scope change
    /// fences the scoped fork display, the retained fork result for this Host
    /// supplies the child identity instead of turning the operation into a
    /// failure.
    @discardableResult
    func forkSession(hostId: String, sessionId: String) async -> String? {
        #if DEBUG
        if let forkSessionOverride {
            return await forkSessionOverride(hostId, sessionId)
        }
        #endif
        do {
            try await dispatch(.forkSessionAt(session: SessionRef(hostId: hostId, sessionId: sessionId)))
        } catch {
            refresh(.sessionManagement)
            return nil
        }
        refresh(.sessionManagement)
        let management = sessionManagement
        if let fork = management?.fork,
           fork.status == .confirmed,
           let childId = fork.childSessionId,
           !childId.isEmpty {
            return childId
        }
        return Self.retainedSessionId(from: management, kind: "fork", hostId: hostId)
    }

    func retainedSessionId(kind: String, hostId: String) -> String? {
        Self.retainedSessionId(from: sessionManagement, kind: kind, hostId: hostId)
    }
}

// MARK: - Pure presentation composition

extension AppStateBridge {
    /// Resolve a retained confirmed session for one Host and mutation kind.
    nonisolated static func retainedSessionId(
        from management: SessionManagementSnapshot?,
        kind: String,
        hostId: String
    ) -> String? {
        guard let retained = management?.retainedMutation,
              retained.kind == kind,
              retained.hostId == hostId,
              !retained.sessionId.isEmpty
        else { return nil }
        return retained.sessionId
    }

    /// The Core create projection carries the Host lifecycle failure even
    /// though the dispatch itself completed. Surface that reason instead of a
    /// generic internal error when no session identity was confirmed.
    nonisolated static func createFailureCode(
        from management: SessionManagementSnapshot?
    ) -> ErrorCode? {
        guard let create = management?.create else { return nil }
        if let error = create.error { return error.code }
        switch create.status {
        case .failed: return .internal
        case .uncertain: return .unknownResult
        default: return nil
        }
    }

    /// Core keeps a cached list in `.content` when a refresh fails. The error
    /// still has to be visible beside that list, with retry, rather than being
    /// hidden behind the success state.
    nonisolated static func inlineSessionListError(_ snapshot: SessionListSnapshot?) -> AppError? {
        guard let snapshot, snapshot.displayState == .content else { return nil }
        return snapshot.error
    }

    /// Core retains the previous Host's rows until the new Host-scoped load
    /// begins. Treat that identity gap as loading so the shell never renders
    /// old-Host rows under the newly selected Host.
    nonisolated static func sessionListDisplayState(
        _ snapshot: SessionListSnapshot?,
        forHostId hostId: String?
    ) -> SessionListDisplayState {
        guard let snapshot, let hostId, snapshot.hostId == hostId else { return .loading }
        return snapshot.displayState
    }

    /// Multi-Agent chips: `[All] [Agent…]` with offline indicators and amber attention.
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
    /// A `nil` `agents` inventory means the list has not loaded yet (loading or
    /// failed), so the status renders as plain Online instead of `0 Agents`.
    nonisolated static func connectionPresentation(
        status: HostConnectionStatus,
        agents: [SessionListAgentSummary]?,
        showingCached: Bool
    ) -> ConnectionPresentation {
        guard let agents else {
            return ConnectionPresentation.host(
                status,
                agentCount: nil,
                showingCached: showingCached
            )
        }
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
