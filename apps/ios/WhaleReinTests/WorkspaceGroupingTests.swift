// Tests for Core-projected workspace summaries and Projects-mode composition.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Workspace summaries bridge")
@MainActor
struct WorkspaceGroupingTests {
    private func loadedBridge(_ scenario: String) async throws -> (AppStateBridge, String) {
        let bridge = try AppStateBridge.scenario(scenario)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        return (bridge, hostId)
    }

    @Test("workspace summaries mirror Core's project counts and order")
    func projectsMirrorCoreWorkspaces() async throws {
        let (bridge, _) = try await loadedBridge("sessions.multi-workspace")
        let projects = bridge.sessionWorkspaces

        #expect(projects.map(\.name) == ["alpha", "beta"])
        #expect(projects.map(\.cwd) == ["/work/alpha", "/work/beta"])
        #expect(projects.map(\.sessionCount) == [2, 1])
        #expect(projects.reduce(0) { $0 + Int($1.sessionCount) } == bridge.sessionRows.count)
        #expect(projects.allSatisfy { $0.instanceId == bridge.sessionAgents.first?.agentId })
    }

    @Test("project sections stay flat for a single-Agent Host")
    func singleAgentProjectsStayFlat() async throws {
        let (bridge, _) = try await loadedBridge("sessions.multi-workspace")
        let sections = AppStateBridge.projectSections(
            workspaces: bridge.sessionWorkspaces,
            agents: bridge.sessionAgents,
            isMultiAgent: bridge.isMultiAgent,
            agentFilter: bridge.agentFilter
        )

        #expect(sections.count == 1)
        #expect(sections[0].agent == nil)
        #expect(sections[0].projects == bridge.sessionWorkspaces)
    }

    @Test("Windows paths use Core's normalized project names")
    func windowsPathsUseCoreProjectNames() async throws {
        let (bridge, _) = try await loadedBridge("sessions.windows-paths")
        let projects = bridge.sessionWorkspaces

        #expect(Set(projects.map(\.name)) == ["project", "other"])
        #expect(projects.allSatisfy { !$0.name.contains("\\") })
        #expect(bridge.workspaceName(forSessionId: "session-win-a") == "project")
        #expect(bridge.workspaceName(forSessionId: "session-win-b") == "project")
        #expect(bridge.workspaceName(forSessionId: "session-win-c") == "other")
        #expect(bridge.workspaceName(forSessionId: "missing") == nil)
        #expect(bridge.suggestedCreateCwd == "C:\\Users\\me\\")
    }

    @Test("recent create folders deduplicate Core workspaces and honour the limit")
    func recentWorkspacesDeduplicate() async throws {
        let (bridge, _) = try await loadedBridge("sessions.multi-workspace")
        let agentId = try #require(bridge.sessionAgents.first?.agentId)

        let prioritized = bridge.recentWorkspaces(prioritizing: agentId)
        #expect(prioritized.map(\.cwd) == ["/work/alpha", "/work/beta"])
        #expect(Set(prioritized.map(\.cwd)).count == prioritized.count)

        let limited = bridge.recentWorkspaces(prioritizing: nil, limit: 1)
        #expect(limited.count == 1)
        #expect(limited[0].cwd == "/work/alpha")
    }

    @Test("project sections group by Agent only for a multi-Agent Host")
    func projectSectionsGroupOnlyForMultiAgent() {
        let dsh = SessionListAgentSummary(
            agentId: "dsh", name: "DSH", origin: "dsh",
            isOnline: true, needsConfirmationCount: 0
        )
        let codex = SessionListAgentSummary(
            agentId: "codex", name: "Codex", origin: "codex",
            isOnline: false, needsConfirmationCount: 0
        )
        let workspaces = [
            workspace(cwd: "/work/a", instanceId: "dsh"),
            workspace(cwd: "/work/b", instanceId: "codex"),
            workspace(cwd: "/work/c", instanceId: "dsh"),
        ]

        let grouped = AppStateBridge.projectSections(
            workspaces: workspaces,
            agents: [dsh, codex],
            isMultiAgent: true,
            agentFilter: nil
        )
        #expect(grouped.map(\.id) == ["dsh", "codex"])
        #expect(grouped[0].projects.map(\.cwd) == ["/work/a", "/work/c"])
        #expect(grouped[1].projects.map(\.cwd) == ["/work/b"])

        let filtered = AppStateBridge.projectSections(
            workspaces: workspaces,
            agents: [dsh, codex],
            isMultiAgent: true,
            agentFilter: "dsh"
        )
        #expect(filtered.count == 1)
        #expect(filtered[0].agent == nil)
        #expect(filtered[0].projects.count == workspaces.count)
    }

    private func workspace(cwd: String, instanceId: String) -> WorkspaceSummaryView {
        WorkspaceSummaryView(
            cwd: cwd,
            name: String(cwd.split(separator: "/").last ?? "project"),
            instanceId: instanceId,
            sessionCount: 1,
            activeCount: 0,
            latestUpdatedAtUnixMs: 1_700_000_000_000
        )
    }
}
