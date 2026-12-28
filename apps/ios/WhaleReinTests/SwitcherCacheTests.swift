// Tests for Core-projected session list state: display state, Agent/workspace
// filters, search, archive visibility, and pagination through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session list bridge")
@MainActor
struct SwitcherCacheTests {
    private func loadedBridge() async throws -> (AppStateBridge, String) {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        return (bridge, hostId)
    }

    @Test("loadSessions projects Core's content state without Swift-side rows")
    func loadSessionsProjectsCoreSnapshot() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        await bridge.loadSessions(hostId: hostId)

        #expect(bridge.sessionHostId == hostId)
        #expect(bridge.displayState == .content)
        #expect(bridge.sessionRows.count == 3)
        #expect(bridge.sessionWorkspaces.count == 2)
        #expect(bridge.sessionAgents.count == 1)
        #expect(bridge.isMultiAgent == false)
        #expect(bridge.agentFilter == nil)
        #expect(bridge.cwdFilter == nil)
        #expect(bridge.sessionList?.showingCached == false)
        #expect(bridge.hasMoreSessions == false)
        #expect(bridge.isLoadingMoreSessions == false)
        #expect(bridge.sessionQuery.isEmpty)
    }

    @Test("setShowsArchived dispatches to Core and exposes archivedCount")
    func toggleShowsArchived() async throws {
        let (bridge, _) = try await loadedBridge()
        #expect(bridge.archivedCount == 1)

        try await bridge.dispatch(.setShowsArchived(showsArchived: true))
        #expect(bridge.showsArchived == true)
        #expect(bridge.sessionRows.contains { $0.archived })

        try await bridge.dispatch(.setShowsArchived(showsArchived: false))
        #expect(bridge.showsArchived == false)
    }

    @Test("a failed refresh is surfaced while Core keeps the cached rows visible")
    func inlineErrorAccompaniesCachedContent() async throws {
        let (bridge, _) = try await loadedBridge()
        var snapshot = try #require(bridge.sessionList)
        snapshot.displayState = .content
        snapshot.error = AppError(code: .hostOffline, retryable: true)

        #expect(
            AppStateBridge.inlineSessionListError(snapshot)?.code == .hostOffline,
            "Core keeps cached rows in content state, so the view must still show the refresh error"
        )

        snapshot.connectionPresentation = .hostOffline(cached: true)
        #expect(
            AppStateBridge.inlineSessionListError(snapshot) == nil,
            "when the header badge already reports hostOffline(cached: true), suppress the duplicate inline hostOffline row"
        )

        snapshot.error = AppError(code: .unauthorized, retryable: false)
        #expect(
            AppStateBridge.inlineSessionListError(snapshot)?.code == .unauthorized,
            "non-offline refresh errors remain visible even while showing cached offline rows"
        )

        snapshot.displayState = .failed
        #expect(
            AppStateBridge.inlineSessionListError(snapshot) == nil,
            "the full failure state owns the error when there are no rows"
        )
    }

    @Test("the displayed Host identity gaps are loading, not stale rows")
    func displayStateMatchesTheSelectedHost() async throws {
        let (bridge, hostId) = try await loadedBridge()

        #expect(
            AppStateBridge.sessionListDisplayState(bridge.sessionList, forHostId: hostId)
                == .content
        )
        #expect(
            AppStateBridge.sessionListDisplayState(bridge.sessionList, forHostId: "another-host")
                == .loading
        )
        #expect(
            AppStateBridge.sessionListDisplayState(nil, forHostId: hostId) == .loading
        )
    }

    @Test("core workspace filter scopes and restores the rows")
    func workspaceFilterScopesRows() async throws {
        let (bridge, _) = try await loadedBridge()

        await bridge.setSessionWorkspaceFilter("/work/alpha")

        #expect(bridge.cwdFilter == "/work/alpha")
        #expect(bridge.sessionRows.count == 2)
        #expect(bridge.sessionRows.allSatisfy { $0.cwd == "/work/alpha" })

        await bridge.setSessionWorkspaceFilter(nil)

        #expect(bridge.cwdFilter == nil)
        #expect(bridge.sessionRows.count == 3)
    }

    @Test("core Agent filter scopes rows and empty results report the empty state")
    func agentFilterScopesRows() async throws {
        let (bridge, _) = try await loadedBridge()
        let agentId = try #require(bridge.sessionAgents.first?.agentId)

        await bridge.setSessionAgentFilter(agentId)

        #expect(bridge.agentFilter == agentId)
        #expect(bridge.sessionRows.count == 3)

        await bridge.setSessionAgentFilter("agent-missing")

        #expect(bridge.agentFilter == "agent-missing")
        #expect(bridge.sessionRows.isEmpty)
        #expect(bridge.displayState == .empty)

        await bridge.setSessionAgentFilter(nil)

        #expect(bridge.agentFilter == nil)
        #expect(bridge.displayState == .content)
    }

    @Test("search dispatches to Core and replaces page 1")
    func searchFiltersThroughCore() async throws {
        let (bridge, _) = try await loadedBridge()

        try await bridge.dispatch(.searchSessions(query: "Beta"))

        #expect(bridge.sessionQuery == "Beta")
        #expect(bridge.sessionRows.map(\.sessionId) == ["session-c"])
    }

    @Test("loadMoreSessions is a no-op when Core reports no further pages")
    func loadMoreIsNoOpWithoutPages() async throws {
        let (bridge, _) = try await loadedBridge()
        let before = bridge.sessionRows

        await bridge.loadMoreSessions()

        #expect(bridge.sessionRows == before)
        #expect(bridge.hasMoreSessions == false)
    }
}
