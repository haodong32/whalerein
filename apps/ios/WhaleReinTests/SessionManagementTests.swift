// Tests for session management (model catalog, details, create, fork) through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session management bridge")
@MainActor
struct SessionManagementTests {
    @Test("ready scenario loads model catalog, session model, and details")
    func loadsCatalogAndDetails() async throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let sessionId = try #require(bridge.sessionRows.first?.sessionId)

        await bridge.loadSessionDetails(hostId: hostId, sessionId: sessionId)
        #expect(bridge.sessionManagement?.detailsStatus == .ready)
        #expect(bridge.sessionManagement?.details?.sessionId == sessionId)

        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
        #expect(bridge.sessionManagement?.catalogStatus == .ready)
        #expect(bridge.sessionManagement?.catalog != nil)
    }

    @Test("create support probe populates agents for the host")
    func loadsCreateSupport() async throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.sessionManagement != nil)
    }
}
