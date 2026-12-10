// Tests for session list loading and archived visibility through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session list bridge")
@MainActor
struct SwitcherCacheTests {
    @Test("loadSessions populates sessionList snapshot for the requested host")
    func loadSessionsPopulatesSnapshot() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        #expect(bridge.sessionHostId == hostId)
        #expect(bridge.sessionList?.status == .ready)
        #expect(!bridge.visibleSessions.isEmpty)
    }

    @Test("setShowsArchived dispatches to Core and updates snapshot")
    func toggleShowsArchived() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        try await bridge.dispatch(.setShowsArchived(showsArchived: true))
        bridge.refresh(.sessionList)
        #expect(bridge.sessionList?.showsArchived == true)
        try await bridge.dispatch(.setShowsArchived(showsArchived: false))
        bridge.refresh(.sessionList)
        #expect(bridge.sessionList?.showsArchived == false)
    }
}
