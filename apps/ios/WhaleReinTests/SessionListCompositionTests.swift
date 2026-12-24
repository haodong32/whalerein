// Regressions for one-row-per-session composition and Multi-Agent chips.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session list composition")
struct SessionListCompositionTests {
    private func row(
        id: String,
        status: SessionStatus,
        agentId: String = "agent-a",
        agentName: String? = "DSH",
        workspaceName: String? = "alpha"
    ) -> SessionRow {
        SessionRow(
            hostId: "host-a",
            sessionId: id,
            title: id,
            cwd: "/work/alpha",
            createdAtUnixMs: 1,
            updatedAtUnixMs: 2,
            running: status == .running,
            agentAvailable: true,
            blank: false,
            archived: false,
            queuedPrompts: 0,
            instanceId: agentId,
            agentName: agentName,
            agentOrigin: "dsh",
            workspaceName: workspaceName,
            canFork: false,
            status: status,
            pinned: status == .running || status == .needsConfirmation
        )
    }

    @Test("pinned rows are exactly Core's needsConfirmation and running rows")
    func pinnedRowsMatchCoreStatus() {
        let rows = [
            row(id: "running", status: .running),
            row(id: "idle", status: .idle),
            row(id: "confirm", status: .needsConfirmation),
            row(id: "queued", status: .queued),
        ]

        let pinned = AppStateBridge.pinnedRows(rows)

        #expect(pinned.map(\.sessionId) == ["running", "confirm"])
    }

    @Test("recent rows exclude the pinned section so every session renders once")
    func recentRowsExcludePinned() {
        let rows = [
            row(id: "running", status: .running),
            row(id: "idle", status: .idle),
            row(id: "confirm", status: .needsConfirmation),
            row(id: "queued", status: .queued),
        ]

        let pinned = AppStateBridge.pinnedRows(rows)
        let recent = AppStateBridge.recentRows(rows)
        let all = pinned + recent

        #expect(recent.map(\.sessionId) == ["idle", "queued"])
        #expect(Set(all.map(\.sessionId)) == Set(rows.map(\.sessionId)))
        #expect(all.count == rows.count)
    }

    @Test("Multi-Agent chips mirror Core agents, filters and needs-confirmation")
    func agentChipsMirrorCore() {
        let agents = [
            SessionListAgentSummary(
                agentId: "dsh", name: "DSH", origin: "dsh",
                isOnline: true, needsConfirmationCount: 2
            ),
            SessionListAgentSummary(
                agentId: "codex", name: "Codex", origin: "codex",
                isOnline: false, needsConfirmationCount: 1
            ),
        ]

        let chips = AppStateBridge.agentChips(
            agents: agents,
            agentFilter: "codex",
            isMultiAgent: true,
            allTitle: "All"
        )

        #expect(chips.map(\.id) == [SessionAgentChip.allId, "dsh", "codex"])
        #expect(chips.map(\.title) == ["All", "DSH", "Codex"])
        #expect(chips[0].isAll)
        #expect(chips[0].isSelected == false)
        #expect(chips[1].isOnline)
        #expect(chips[1].needsAttention)
        #expect(chips[2].isSelected)
        #expect(chips[2].needsAttention == false)
    }

    @Test("single-Agent hosts expose no filter chips")
    func singleAgentHasNoChips() {
        let agents = [
            SessionListAgentSummary(
                agentId: "dsh", name: "DSH", origin: "dsh",
                isOnline: true, needsConfirmationCount: 1
            ),
        ]

        let chips = AppStateBridge.agentChips(
            agents: agents,
            agentFilter: nil,
            isMultiAgent: false,
            allTitle: "All"
        )

        #expect(chips.isEmpty)
    }
}
