// Regressions for one-row-per-session composition in the workbench.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session list composition")
struct SessionListCompositionTests {
    private func row(
        id: String,
        status: SessionStatus,
        agentId: String = "agent-a"
    ) -> SessionRow {
        SessionRow(
            hostId: "host-a",
            sessionId: id,
            title: id,
            cwd: "/work/a",
            createdAtUnixMs: 1,
            updatedAtUnixMs: 2,
            running: status == .running,
            agentAvailable: true,
            blank: false,
            archived: false,
            queuedPrompts: 0,
            instanceId: agentId,
            canFork: false,
            status: status
        )
    }

    private func section(
        agentId: String,
        name: String,
        sessions: [SessionRow]
    ) -> AgentSessionSection {
        AgentSessionSection(
            id: agentId,
            agentId: agentId,
            name: name,
            isOnline: true,
            folders: [
                SessionFolderGroup(
                    id: "workspace-\(agentId)",
                    name: "Workspace",
                    path: "/work/a",
                    sessions: sessions
                ),
            ]
        )
    }

    @Test("Projects sections exclude sessions owned by the pinned active section")
    func projectsSectionsExcludePinnedActiveSessions() {
        let running = row(id: "session-running", status: .running)
        let needsConfirmation = row(id: "session-confirm", status: .needsConfirmation)
        let idle = row(id: "session-idle", status: .idle)
        let sections = [
            section(agentId: "agent-a", name: "DSH", sessions: [running, idle]),
            section(agentId: "agent-b", name: "Codex", sessions: [needsConfirmation]),
        ]
        let pinned = Set([running.sessionId, needsConfirmation.sessionId])

        let grouped = SessionListSections.grouped(sections, pinnedSessionIds: pinned)

        #expect(grouped.count == 1)
        #expect(grouped.flatMap { $0.folders.flatMap(\.sessions) }.map(\.sessionId) == ["session-idle"])
        #expect(grouped.flatMap { $0.folders.flatMap(\.sessions) }.allSatisfy { !pinned.contains($0.sessionId) })
    }

    @Test("sections without pinned sessions are unchanged")
    func sectionsWithoutPinnedSessionsAreUnchanged() {
        let idle = row(id: "session-idle", status: .idle)
        let sections = [section(agentId: "agent-a", name: "DSH", sessions: [idle])]

        let grouped = SessionListSections.grouped(sections, pinnedSessionIds: [])

        #expect(grouped == sections)
    }
}
