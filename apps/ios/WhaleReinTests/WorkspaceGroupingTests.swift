// Tests for Rust-projected workspace groups surfaced through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Workspace grouping bridge")
@MainActor
struct WorkspaceGroupingTests {
    @Test("ready scenario projects workspace groups and resolves rows per group")
    func projectsWorkspaceGroups() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        #expect(!bridge.sessionRows.isEmpty)
        #expect(!bridge.workspaceGroups.isEmpty)
        let resolvedCount = bridge.workspaceGroups.reduce(0) { $0 + bridge.sessions(in: $1).count }
        #expect(resolvedCount == bridge.visibleSessions.count)
    }

    @Test("agent sections place online Agents first and keep every row once")
    func agentSectionsPreserveRows() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadSessionAgents(hostId: hostId)
        let sections = bridge.agentSessionSections
        #expect(!sections.isEmpty)
        let count = sections.reduce(0) { total, section in
            total + section.folders.reduce(0) { $0 + $1.sessions.count }
        }
        #expect(count == bridge.visibleSessions.count)
        let firstOffline = sections.firstIndex(where: { !$0.isOnline })
        let lastOnline = sections.lastIndex(where: \.isOnline)
        if let firstOffline, let lastOnline {
            #expect(lastOnline < firstOffline)
        }
        #expect(bridge.recentSessionFolders.count <= 8)
    }
}
