// Session list presentation state: Host-scoped, sorted by recent activity, with
// a last-session continuation affordance and a cached/offline indicator.
// Concurrent load requests coalesce to the latest requested Host instead of the
// older in-flight request winning; cached state clears as soon as a live load
// succeeds.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class SessionListModel {
    enum LoadState: Equatable {
        case idle
        case loading
        case loaded
        case failed(AppErrorCode)
    }

    /// One business state for the switcher lists; this model owns the session
    /// part and the cached indicator.
    private(set) var state = SessionsState()

    var sessions: [SessionSummary] {
        bridgeRows ?? state.sessions.value ?? snapshots[hostId]?.sessions ?? []
    }
    var isShowingCached: Bool {
        if bridgeRows != nil { return bridgeCached }
        if case .failed = state.sessions, hasSavedSnapshot { return true }
        return state.sessions.value != nil ? state.showingCached : (snapshots[hostId]?.cached ?? false)
    }
    var hasSavedSnapshot: Bool { bridgeRows != nil || snapshots[hostId] != nil }
    var hostId: String { bridgeRows != nil ? requestedHostId : state.hostId }
    var loadState: LoadState {
        if let bridgeStatus {
            switch bridgeStatus {
            case .idle: return .idle
            case .loading: return .loading
            case .ready: return .loaded
            case .failed: return .failed(.internalError)
            }
        }
        return Self.legacy(state.sessions)
    }
    var errorKey: L10nKey? { bridgeErrorKey ?? state.sessions.error.map { L10nKey.errorKey(for: $0) } }

    private static func legacy(_ load: Load<[SessionSummary]>) -> LoadState {
        switch load {
        case .idle: .idle
        case .loading: .loading
        case .loaded: .loaded
        case .failed(let code): .failed(code)
        }
    }

    private let service: any SessionService
    private let preferences: PreferencesStore
    /// Shared Rust controller; `nil` keeps the fixture service path.
    private var appState: AppStateBridge?
    private var bridgeHostId: String?
    private var bridgeRows: [SessionSummary]?
    private var bridgeGroups: [WorkspaceGroup]?
    private var bridgeStatus: LoadStatus?
    private var bridgeCached = false
    private var bridgeArchivedCount = 0
    private var bridgeErrorKey: L10nKey?
    private var bridgeShowsArchived: Bool?

    /// Whether the switcher shows sessions the source reports as archived.
    private(set) var showsArchived: Bool

    private var requestedHostId = ""
    private var isLoadInFlight = false
    private var reloadRequested = false
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private var snapshots: [String: (sessions: [SessionSummary], cached: Bool)] = [:]
    private var cacheGeneration: UInt64 = 0
    var agentChoices: [SessionAgentChoice] { state.agentsByHost[hostId] ?? [] }

    var selectedAgentId: String? {
        get { state.selectedAgentId }
        set { state = SessionsReduce.reduce(state, .agentSelected(newValue)) }
    }

    func agentName(for session: SessionSummary) -> String? {
        guard let id = session.agentId else { return nil }
        return agentChoices.first { $0.id == id }?.name
    }

    func loadAgents(hostId: String) async {
        guard let agents = try? await service.sessionAgents(hostId: hostId),
              !Task.isCancelled, requestedHostId == hostId else { return }
        let sorted = agents.sorted {
            $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
        state = SessionsReduce.reduce(state, .agentsLoaded(hostId: hostId, agents: sorted))
    }

    init(service: any SessionService, preferences: PreferencesStore) {
        self.service = service
        self.preferences = preferences
        showsArchived = preferences.value.showsArchivedSessions
    }

    /// Rows the switcher renders: archived sessions only appear on request.
    var visibleSessions: [SessionSummary] {
        sessions.filter { session in
            (showsArchived || !session.archived)
                && (selectedAgentId == nil || selectedAgentId == session.agentId)
        }
    }

    var archivedCount: Int {
        bridgeRows != nil ? bridgeArchivedCount : sessions.reduce(0) { $0 + ($1.archived ? 1 : 0) }
    }

    func setShowsArchived(_ value: Bool) {
        guard value != showsArchived else { return }
        showsArchived = value
        preferences.update { $0.showsArchivedSessions = value }
        if let appState {
            Task { try? await appState.dispatch(.setShowsArchived(showsArchived: value)) }
        }
    }

    /// Sessions grouped by workspace for the switcher. A single workspace
    /// yields one group so callers can decide whether to show section headers.
    var workspaceGroups: [WorkspaceGroup] {
        if let bridgeGroups { return bridgeGroups }
        return WorkspaceGrouping.groups(for: visibleSessions, otherName: L10n.sessionsWorkspaceOther.string)
    }

    var hasMultipleWorkspaces: Bool { workspaceGroups.count > 1 }

    var continueSession: SessionSummary? {
        guard let last = preferences.value.lastSessionId else { return nil }
        return visibleSessions.first { $0.sessionId == last }
    }

    var isEmpty: Bool { loadState == .loaded && visibleSessions.isEmpty }

    func load(hostId: String) async {
        requestedHostId = hostId
        if let appState = ensureBridge(hostId: hostId) {
            bridgeStatus = .loading
            do {
                try await appState.dispatch(.loadSessions(hostId: hostId))
                appState.refreshAll()
            } catch {
                bridgeStatus = .failed
                bridgeErrorKey = L10nKey.errorKey(for: code(for: error))
            }
            return
        }
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        requestedHostId = hostId
        if isLoadInFlight {
            reloadRequested = true
            await withCheckedContinuation { continuation in
                waiters.append(continuation)
            }
            return
        }
        isLoadInFlight = true
        var shouldReload = true
        while shouldReload {
            reloadRequested = false
            await fetch(hostId: requestedHostId)
            shouldReload = reloadRequested
        }
        isLoadInFlight = false
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume()
        }
    }

    /// Reuses a snapshot only for the Host that produced it.
    @discardableResult
    func restoreSnapshot(hostId: String) -> Bool {
        if bridgeHostId == hostId, bridgeRows != nil {
            requestedHostId = hostId
            return true
        }
        guard let snapshot = snapshots[hostId] else { return false }
        requestedHostId = hostId
        reloadRequested = false
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        state = SessionsReduce.reduce(state, .sessionsLoaded(snapshot.sessions, cached: snapshot.cached))
        return true
    }

    func rememberOpened(_ session: SessionSummary) {
        preferences.update {
            $0.lastHostId = hostId
            $0.lastSessionId = session.sessionId
            $0.lastSessionTitle = session.title
        }
    }

    func isLastOpened(_ session: SessionSummary) -> Bool {
        preferences.value.lastSessionId == session.sessionId
            && preferences.value.lastHostId == hostId
    }

    func reset() {
        state = SessionsReduce.reduce(state, .reset)
        bridgeRows = nil
        bridgeGroups = nil
        bridgeStatus = nil
        bridgeHostId = nil
        bridgeErrorKey = nil
        requestedHostId = ""
        snapshots.removeAll()
        cacheGeneration &+= 1
        reloadRequested = false
    }

    private func fetch(hostId: String) async {
        let generation = cacheGeneration
        guard let fallback = service as? any SessionInventoryFallback else {
            state = SessionsReduce.reduce(state, .sessionsFailed(.integrationUnavailable))
            return
        }
        state = SessionsReduce.reduce(state, .sessionsLoadStarted(hostId: hostId))
        do {
            let loaded = try await fallback.sessions(hostId: hostId)
            apply(loaded, hostId: hostId, generation: generation)
        } catch {
            let code = (error as? SessionServiceError)?.code ?? .internalError
            if code == .hostOffline {
                do {
                    let cached = try await fallback.cachedSessions(hostId: hostId)
                    apply(cached, hostId: hostId, generation: generation, cached: true)
                } catch {
                    fail(error, hostId: hostId, generation: generation)
                }
            } else {
                fail(error, hostId: hostId, generation: generation)
            }
        }
    }

    private func apply(
        _ loaded: [SessionSummary],
        hostId: String,
        generation: UInt64,
        cached: Bool = false
    ) {
        guard generation == cacheGeneration else { return }
        let sorted = loaded.sorted { lhs, rhs in
            if lhs.updatedAtUnixMs == rhs.updatedAtUnixMs {
                return lhs.sessionId < rhs.sessionId
            }
            return lhs.updatedAtUnixMs > rhs.updatedAtUnixMs
        }
        snapshots[hostId] = (sorted, cached)
        guard requestedHostId == hostId else { return }
        state = SessionsReduce.reduce(state, .sessionsLoaded(sorted, cached: cached))
    }

    private func fail(_ error: Error, hostId: String, generation: UInt64) {
        guard generation == cacheGeneration, requestedHostId == hostId else { return }
        let code = (error as? SessionServiceError)?.code ?? .internalError
        state = SessionsReduce.reduce(state, .sessionsFailed(code))
    }

    private func code(for error: Error) -> AppErrorCode {
        error.appErrorCode
    }

    private func ensureBridge(hostId: String) -> AppStateBridge? {
        if let appState, bridgeHostId == hostId { return appState }
        appState = nil
        bridgeHostId = hostId
        guard let provider = service as? any AppStateProviding,
              let bridge = provider.appStateBridge(hostId: hostId, sessionId: "") else { return nil }
        appState = bridge
        bridge.addSnapshotObserver { [weak self] snapshot in
            self?.applyBridge(snapshot)
        }
        return bridge
    }

    private func applyBridge(_ snapshot: StoreSnapshot) {
        let list: SessionListSnapshot
        switch snapshot {
        case let .sessionList(value):
            list = value
        case let .all(value):
            list = value.sessionList
        default:
            return
        }
        
        guard list.hostId == requestedHostId else { return }
        let rows = list.rows.map { row in
            SessionSummary(
                sessionId: row.sessionId,
                title: row.title,
                updatedAtUnixMs: row.updatedAtUnixMs,
                cwd: row.cwd,
                running: row.running,
                archived: row.archived,
                agentId: row.instanceId.isEmpty ? nil : row.instanceId
            )
        }
        bridgeRows = rows
        bridgeStatus = list.status
        bridgeCached = list.showingCached
        bridgeArchivedCount = Int(list.archivedCount)
        bridgeErrorKey = list.error == nil ? nil : .commonError
        bridgeShowsArchived = list.showsArchived
        if showsArchived != list.showsArchived {
            showsArchived = list.showsArchived
        }
        let visible = rows.filter { row in
            (showsArchived || !row.archived)
                && (selectedAgentId == nil || selectedAgentId == row.agentId)
        }
        bridgeGroups = list.groups.map { group in
            WorkspaceGroup(
                id: group.id,
                name: group.name,
                path: group.path,
                sessions: visible.filter { group.sessionIds.contains($0.sessionId) }
            )
        }
    }
}
