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

    @Test("iOS folders mirror Core workspace groups")
    func foldersMirrorCoreGroups() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadSessionAgents(hostId: hostId)
        let core = Dictionary(uniqueKeysWithValues: bridge.workspaceGroups.map { ($0.id, $0) })
        for section in bridge.agentSessionSections {
            for folder in section.folders {
                let group = try #require(core[folder.id])
                #expect(group.name == folder.name)
                #expect(group.path == folder.path)
                #expect(Set(group.sessionIds) == Set(folder.sessions.map(\.sessionId)))
            }
        }
        for folder in bridge.recentSessionFolders {
            let group = try #require(core[folder.id])
            #expect(group.name == folder.name)
            #expect(group.path == folder.path)
        }
    }

    @Test("Windows path variants use Core's normalized folder names")
    func windowsPathsUseCoreGroups() async throws {
        let bridge = try AppStateBridge.scenario("sessions.windows-paths")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadSessionAgents(hostId: hostId)
        let groups = bridge.workspaceGroups
        #expect(groups.count == 2)
        let project = try #require(groups.first { $0.name == "project" })
        #expect(project.sessionIds.count == 2)
        let sections = bridge.agentSessionSections
        let folders = sections.flatMap(\.folders)
        #expect(folders.count == 2)
        #expect(folders.contains { $0.name == "project" && $0.sessions.count == 2 })
        #expect(!folders.contains { $0.name.contains("\\") })
        #expect(bridge.workspaceName(forSessionId: "session-win-a") == "project")
        #expect(bridge.workspaceName(forSessionId: "session-win-c") == "other")
        #expect(bridge.workspaceName(forSessionId: "missing") == nil)
        #expect(bridge.suggestedCreateCwd == "C:\\Users\\me\\")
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
        #expect(bridge.recentSessionFolders.allSatisfy { $0.path != nil })
        #expect(bridge.recentSessionFolders.count <= 8)
    }
}
