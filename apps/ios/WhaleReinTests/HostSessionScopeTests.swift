// Tests for Host-scoped session list switching through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Host session scope bridge")
@MainActor
struct HostSessionScopeTests {
    @Test("loading sessions scopes rows to the requested host")
    func scopesToRequestedHost() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        #expect(bridge.sessionHostId == hostId)
        #expect(bridge.sessionList?.status == .ready)
    }
}
