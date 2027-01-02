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

/// OTH-3 / BUG-058: the create sheet's remote-browser vs custom-path choice
/// must follow the authoritative Host connection projection, not the stale
/// summary `HostRow.online` flag.
@Suite("Create sheet directory browse mode")
@MainActor
struct SessionCreateDirectoryBrowseModeTests {
    private func mismatchBridge(
        online: Bool,
        connection: HostConnectionState,
        code: String? = nil
    ) throws -> (bridge: AppStateBridge, hostId: String) {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var shell = try #require(bridge.shell)
        var host = try #require(shell.hosts.first)
        host.online = online
        host.connection = connection
        host.connectionCode = code
        shell.hosts = [host]
        shell.revision &+= 1
        bridge.apply(.shell(shell))
        return (bridge, host.hostId)
    }

    @Test("projected connection status maps to the matching directory affordance")
    func projectedStatusMapsToBrowseMode() {
        let cases: [(HostConnectionStatus, SessionCreateDirectoryBrowseMode)] = [
            (.connected, .remoteBrowser),
            (.degraded, .remoteBrowser),
            (.unknown, .customPath),
            (.connecting, .customPath),
            (.reconnecting, .customPath),
            (.disconnected, .customPath),
            (.offline, .customPath),
            (.unavailable("revoked"), .customPath),
            (.unavailable("host_offline"), .customPath),
        ]
        for (status, expected) in cases {
            #expect(
                SessionCreatePresentation.directoryBrowseMode(status: status) == expected,
                "\(status)"
            )
        }
    }

    @Test("a Host connection snapshot outranks stale summary online for remote browse")
    func authoritativeStatusOutranksStaleOnline() throws {
        // Summary says online, but this device's connection is terminal offline:
        // remote browsing must fall back to the custom-path sheet.
        let offline = try mismatchBridge(
            online: true,
            connection: .offline,
            code: "host_offline"
        )
        let offlineHost = try #require(offline.bridge.host(offline.hostId))
        #expect(offlineHost.online, "fixture keeps the stale raw online flag")
        #expect(
            SessionCreatePresentation.directoryBrowseMode(
                bridge: offline.bridge,
                hostId: offline.hostId
            ) == .customPath
        )

        // Summary says offline, but this device holds a connected snapshot:
        // the live Host still gets the remote browser.
        let connected = try mismatchBridge(online: false, connection: .connected)
        let connectedHost = try #require(connected.bridge.host(connected.hostId))
        #expect(!connectedHost.online, "fixture keeps the stale raw offline flag")
        #expect(
            SessionCreatePresentation.directoryBrowseMode(
                bridge: connected.bridge,
                hostId: connected.hostId
            ) == .remoteBrowser
        )
    }

    @Test("without a Host connection snapshot the summary online flag is the fallback")
    func preSnapshotFallbackUsesSummaryOnline() throws {
        let fallbackOnline = try mismatchBridge(online: true, connection: .neverOpened)
        #expect(
            SessionCreatePresentation.directoryBrowseMode(
                bridge: fallbackOnline.bridge,
                hostId: fallbackOnline.hostId
            ) == .remoteBrowser
        )

        let fallbackOffline = try mismatchBridge(online: false, connection: .neverOpened)
        #expect(
            SessionCreatePresentation.directoryBrowseMode(
                bridge: fallbackOffline.bridge,
                hostId: fallbackOffline.hostId
            ) == .customPath
        )
    }

    @Test("BUG-66: agentOptions disambiguates duplicate Agent names with subtitle")
    func agentOptionsDisambiguatesDuplicateNames() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        await bridge.loadSessions(hostId: "host-local")
        await bridge.loadCreateSupport(hostId: "host-local")
        var management = try #require(bridge.sessionManagement)
        let template = try #require(management.agents.first)

        var dshWork = template
        dshWork.agentId = "dsh-work"
        dshWork.name = "DSH"
        dshWork.profile = "work"
        dshWork.availability = "online"

        var dshPersonal = template
        dshPersonal.agentId = "dsh-personal"
        dshPersonal.name = "DSH"
        dshPersonal.profile = "personal"
        dshPersonal.availability = "online"

        var codex = template
        codex.agentId = "codex-1"
        codex.name = "Codex"
        codex.profile = "default"
        codex.availability = "online"

        management.revision += 1
        management.agentsHostId = "host-local"
        management.agents = [dshWork, dshPersonal, codex]
        bridge.apply(.sessionManagement(management))

        let options = SessionCreatePresentation.agentOptions(bridge: bridge, hostId: "host-local")
        #expect(options.count == 3)
        #expect(options[0].subtitle == "work", "duplicate Agent name must surface disambiguating profile subtitle")
        #expect(options[1].subtitle == "personal", "duplicate Agent name must surface disambiguating profile subtitle")
        #expect(options[2].subtitle == nil, "unique Agent name should not show redundant subtitle")

        // Boundary: empty or colliding profiles fall back to agentId.
        var dshEmpty = dshWork
        dshEmpty.agentId = "dsh-empty"
        dshEmpty.profile = ""
        var dshSameA = dshWork
        dshSameA.agentId = "dsh-a"
        dshSameA.profile = "default"
        var dshSameB = dshWork
        dshSameB.agentId = "dsh-b"
        dshSameB.profile = "default"

        management.revision += 1
        management.agents = [dshEmpty, dshSameA, dshSameB, codex]
        bridge.apply(.sessionManagement(management))

        let fallbackOptions = SessionCreatePresentation.agentOptions(bridge: bridge, hostId: "host-local")
        #expect(fallbackOptions.map(\.subtitle) == ["dsh-empty", "dsh-a", "dsh-b", nil])
    }
}
