// The create sheet seeds its Agent and folder from Core's instance-scoped
// session-list projection. The old global UserDefaults memory is gone, so a
// stale default must never influence a sheet.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session create seeding")
@MainActor
struct SessionCreateSeedingTests {
    private func loadedBridge() async throws -> AppStateBridge {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        await bridge.loadSessions(hostId: "host-local")
        await bridge.loadCreateSupport(hostId: "host-local")
        return bridge
    }

    /// Confirm one create so Core records the Host's create preference.
    @discardableResult
    private func confirmedCreate(
        _ bridge: AppStateBridge,
        agentId: String?,
        cwd: String?
    ) async -> String? {
        let created = await bridge.createSession(
            hostId: "host-local",
            request: SessionCreateRequest(
                cwd: cwd,
                workspaceId: nil,
                agentPreset: nil,
                preferredSessionId: nil,
                instanceId: agentId
            )
        )
        return created
    }

    @Test("the sheet seeds its Agent and folder from Core's projection")
    func seedsFromCoreProjection() async throws {
        let bridge = try await loadedBridge()
        #expect(bridge.createAgentId(for: "host-local") == nil)
        #expect(bridge.createCwd(for: "host-local") == "/work/")

        await confirmedCreate(bridge, agentId: "agent-1", cwd: "/work/beta")
        #expect(bridge.createAgentId(for: "host-local") == "agent-1")
        #expect(bridge.createCwd(for: "host-local") == "/work/beta")
        #expect(bridge.createCwdExplicitDefault(for: "host-local") == false)

        let view = SessionCreateView(
            hostId: "host-local",
            bridge: bridge,
            openConversation: { _, _ in }
        )
        #expect(view.agentId == "agent-1")
        #expect(view.directory == .recent("/work/beta"))
    }

    @Test("a remembered Agent default stays distinct from no memory")
    func remembersAgentDefault() async throws {
        let bridge = try await loadedBridge()
        await confirmedCreate(bridge, agentId: "agent-1", cwd: nil)
        #expect(bridge.createCwdExplicitDefault(for: "host-local"))

        let view = SessionCreateView(
            hostId: "host-local",
            bridge: bridge,
            openConversation: { _, _ in }
        )
        #expect(view.agentId == "agent-1")
        #expect(view.directory == .agentDefault)
    }

    @Test("an explicit folder context beats the remembered choice")
    func explicitFolderWins() async throws {
        let bridge = try await loadedBridge()
        await confirmedCreate(bridge, agentId: "agent-1", cwd: "/work/beta")

        let view = SessionCreateView(
            hostId: "host-local",
            initialCwd: "/work/explicit",
            bridge: bridge,
            openConversation: { _, _ in }
        )
        #expect(view.directory == .custom("/work/explicit"))
    }

    @Test("Core's projection is Host-scoped")
    func anotherHostHasNoMemory() async throws {
        let bridge = try await loadedBridge()
        await confirmedCreate(bridge, agentId: "agent-1", cwd: "/work/beta")

        #expect(bridge.createAgentId(for: "host-other") == nil)
        #expect(bridge.createCwd(for: "host-other") == nil)
        #expect(bridge.createCwdExplicitDefault(for: "host-other") == false)
    }

    @Test("a stale UserDefaults memory cannot seed the sheet")
    func userDefaultsCannotSeed() async throws {
        // The deleted `SessionCreateMemory` wrote this key. Even a leftover
        // value written by an old build must not influence the new sheet.
        let legacyKey = "whalerein.sessionCreateMemory.v1"
        let stale = try JSONEncoder().encode([
            "host-local": ["agentId": "agent-legacy", "cwd": "/legacy/path"]
        ])
        UserDefaults.standard.set(stale, forKey: legacyKey)
        defer { UserDefaults.standard.removeObject(forKey: legacyKey) }

        let bridge = try await loadedBridge()
        let view = SessionCreateView(
            hostId: "host-local",
            bridge: bridge,
            openConversation: { _, _ in }
        )
        #expect(view.agentId != "agent-legacy")
        #expect(view.directory != .custom("/legacy/path"))
        #expect(view.directory != .recent("/legacy/path"))
    }

    @Test("remote-browsed folder paths normalize trailing slashes and map to recent or custom")
    func remoteBrowsedFolderDisplayAndChoice() {
        #expect(SessionCreatePresentation.normalizedDisplayPath("/Users/a/Documents/") == "/Users/a/Documents")
        #expect(SessionCreatePresentation.normalizedDisplayPath("/") == "/")
        #expect(SessionCreatePresentation.folderDisplayName(for: "/Users/a/Documents") == "Documents")
        #expect(SessionCreatePresentation.folderDisplayName(for: "/") == "/")
        // A Windows Host reports backslash-separated paths; the custom-folder
        // row must still show only the folder name instead of the whole path.
        #expect(
            SessionCreatePresentation.normalizedDisplayPath(#"C:\Users\a\Documents\"#)
                == #"C:\Users\a\Documents"#
        )
        #expect(SessionCreatePresentation.normalizedDisplayPath(#"C:\"#) == #"C:\"#)
        #expect(
            SessionCreatePresentation.folderDisplayName(for: #"C:\Users\a\Documents"#)
                == "Documents"
        )

        let recent = [
            WorkspaceSummaryView(
                cwd: "/Users/a/proj",
                name: "proj",
                instanceId: "",
                sessionCount: 1,
                activeCount: 0,
                latestUpdatedAtUnixMs: 1
            )
        ]
        #expect(
            SessionCreatePresentation.directoryChoice(
                forPath: "/Users/a/proj/",
                recentWorkspaces: recent
            ) == .recent("/Users/a/proj")
        )
        #expect(
            SessionCreatePresentation.directoryChoice(
                forPath: "/Users/a/Documents/",
                recentWorkspaces: recent
            ) == .custom("/Users/a/Documents")
        )
    }
}
