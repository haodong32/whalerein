// Presentation decisions for the session list: filtered/archived empty copy,
// Host-load overlays, workspace rail ranking/slicing, and inline error
// precedence. The predicates are Core/projection inputs only, so these are unit
// tests rather than UI tests.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session list presentation")
@MainActor
struct SessionListPresentationTests {
    // MARK: - Root list overlay

    @Test("a filtered empty result never renders the unfiltered empty copy")
    func filteredEmptyUsesFilteredCopy() {
        #expect(
            rootOverlay(displayState: .empty, emptyReason: .filtered, filterActive: true)
                == .filteredEmpty
        )
        #expect(
            rootOverlay(displayState: .empty, emptyReason: nil, filterActive: false) == .empty
        )
        #expect(
            rootOverlay(
                displayState: .empty,
                emptyReason: .filtered,
                filterActive: true,
                isSearching: true
            ) == .searchEmpty
        )
        #expect(
            rootOverlay(displayState: .empty, emptyReason: .archivedOnly, filterActive: false)
                == .archivedOnly
        )
    }

    @Test("an inline refresh error owns the content surface over empty copy")
    func inlineErrorWinsOverEmptyCopy() {
        #expect(
            rootOverlay(
                displayState: .content,
                emptyReason: .filtered,
                filterActive: true,
                hasInlineError: true
            ) == .content
        )
        // Without the error the content state still explains a local-filtered
        // zero-row window.
        #expect(
            rootOverlay(displayState: .content, emptyReason: nil, filterActive: true)
                == .filteredEmpty
        )
        #expect(
            rootOverlay(displayState: .content, emptyReason: nil, filterActive: false, rows: 2)
                == .content
        )
    }

    // MARK: - Host load

    @Test("only a successful empty Host load claims there are no computers")
    func hostsPresentationRequiresReadyEmptyLoad() {
        #expect(
            SessionListPresentation.hostsOverlayState(
                hostsEmpty: false,
                loadStatus: .idle,
                loadError: nil
            ) == .content
        )
        // Idle and loading are not an authoritative answer.
        #expect(
            SessionListPresentation.hostsOverlayState(hostsEmpty: true, loadStatus: .idle, loadError: nil)
                == .loading
        )
        #expect(
            SessionListPresentation.hostsOverlayState(
                hostsEmpty: true,
                loadStatus: .loading,
                loadError: nil
            ) == .loading
        )
        // Starting a retry leaves the previous attempt's error in place until
        // the new load settles; the in-flight load must still present loading.
        #expect(
            SessionListPresentation.hostsOverlayState(
                hostsEmpty: true,
                loadStatus: .loading,
                loadError: .hostOffline
            ) == .loading
        )
        #expect(
            SessionListPresentation.hostsOverlayState(hostsEmpty: true, loadStatus: .ready, loadError: nil)
                == .noHosts
        )
        // A failed load reports the failure instead of "no Hosts".
        #expect(
            SessionListPresentation.hostsOverlayState(
                hostsEmpty: true,
                loadStatus: .failed,
                loadError: .hostOffline
            ) == .failed
        )
        #expect(
            SessionListPresentation.hostsOverlayState(
                hostsEmpty: true,
                loadStatus: .ready,
                loadError: .hostOffline
            ) == .failed
        )
    }

    @Test("no enabled agents projects a dedicated guidance overlay instead of failure")
    func noEnabledAgentsOverlay() {
        #expect(
            SessionListPresentation.sessionOverlayState(
                displayState: .empty,
                emptyReason: .noEnabledAgents,
                visibleRowCount: 0,
                filterActive: false,
                isSearching: false,
                hasInlineError: false
            ) == .noEnabledAgents
        )
    }

    @Test("workspace deduplication merges multi-Agent counts symmetrically and keeps active instance")
    func workspaceDeduplicationMergesMultiAgentEntries() {
        let olderActive = WorkspaceSummaryView(
            cwd: "/work/whalerein",
            name: "",
            instanceId: "claude",
            sessionCount: 3,
            activeCount: 1,
            latestUpdatedAtUnixMs: 1_000
        )
        let newerIdle = WorkspaceSummaryView(
            cwd: "/work/whalerein",
            name: "whalerein",
            instanceId: "codex",
            sessionCount: 2,
            activeCount: 0,
            latestUpdatedAtUnixMs: 2_000
        )
        let other = WorkspaceSummaryView(
            cwd: "/work/alpha",
            name: "alpha",
            instanceId: "claude",
            sessionCount: 1,
            activeCount: 0,
            latestUpdatedAtUnixMs: 500
        )
        // Active instance must win regardless of arrival order, even when the
        // inactive entry has a newer timestamp.
        for input in [[olderActive, newerIdle, other], [newerIdle, olderActive, other]] {
            let merged = WorkspaceAppearance.deduplicatedByCwd(input)
            #expect(merged.count == 2)
            #expect(merged[0].cwd == "/work/whalerein")
            #expect(merged[0].name == "whalerein")
            #expect(merged[0].sessionCount == 5)
            #expect(merged[0].activeCount == 1)
            #expect(merged[0].instanceId == "claude")
            #expect(merged[0].latestUpdatedAtUnixMs == 2_000)
        }
        #expect(WorkspaceAppearance.deduplicatedByCwd([]).isEmpty)
        #expect(WorkspaceAppearance.shortPath("/Volumes/dev/workspace/whalerein") == ".../workspace/whalerein")
        #expect(WorkspaceAppearance.shortPath("/work/alpha") == "/work/alpha")
        #expect(WorkspaceAppearance.shortPath(#"C:\Users\dev\repo"#) == ".../dev/repo")
        #expect(WorkspaceAppearance.shortPath("/") == "/")
    }

    @Test("workspace pin storage round-trips deterministically")
    func workspacePinStorageRoundTrip() {
        #expect(WorkspacePinStorage.decode("").isEmpty)
        let encoded = WorkspacePinStorage.encode(["/work/beta", "/work/alpha"])
        #expect(encoded == "/work/alpha\n/work/beta")
        #expect(WorkspacePinStorage.decode(encoded) == ["/work/alpha", "/work/beta"])
    }

    @Test("workspace rail ranking, pin scaling, directory anchor, and cold-selection promotion")
    func workspaceRailSliceBehavior() {
        let workspaces = (1...12).map { index in
            WorkspaceSummaryView(
                cwd: "/work/p\(String(format: "%02d", index))",
                name: "p\(String(format: "%02d", index))",
                instanceId: "agent-1",
                sessionCount: 1,
                activeCount: index == 10 ? 1 : 0,
                latestUpdatedAtUnixMs: Int64(1000 - index)
            )
        }
        let defaultSlice = WorkspaceAppearance.railSlice(
            from: workspaces,
            selectedCwd: nil,
            pinnedCwds: ["/work/p08"]
        )
        #expect(defaultSlice.totalCount == 12)
        #expect(defaultSlice.railLimit == 5)
        #expect(defaultSlice.showsDirectoryAnchor)
        #expect(defaultSlice.coldSelectedCwd == nil)
        // Active (p10) > Pinned (p08) > Recency (p01, p02, p03).
        #expect(defaultSlice.displayed.map(\.cwd) == [
            "/work/p10", "/work/p08", "/work/p01", "/work/p02", "/work/p03",
        ])

        // Cold-selected workspace is promoted to index 0 while preserving cap.
        let coldSlice = WorkspaceAppearance.railSlice(
            from: workspaces,
            selectedCwd: "/work/p12",
            pinnedCwds: ["/work/p08"]
        )
        #expect(coldSlice.coldSelectedCwd == "/work/p12")
        #expect(coldSlice.displayed.count == 5)
        #expect(coldSlice.displayed.first?.cwd == "/work/p12")

        // Pin scaling caps at 10.
        let manyPins = Set(workspaces.map(\.cwd))
        let cappedSlice = WorkspaceAppearance.railSlice(
            from: workspaces,
            selectedCwd: nil,
            pinnedCwds: manyPins
        )
        #expect(cappedSlice.railLimit == 10)
        #expect(cappedSlice.showsDirectoryAnchor)
    }

    @Test("workspace search uses multi-word AND matching across name and cwd")
    func workspaceMultiWordMatching() {
        let workspaces = [
            WorkspaceSummaryView(
                cwd: "/Volumes/dev/worktrees/ios-sim",
                name: "ios-sim",
                instanceId: "a",
                sessionCount: 2,
                activeCount: 0,
                latestUpdatedAtUnixMs: 100
            ),
            WorkspaceSummaryView(
                cwd: "/work/alpha",
                name: "alpha",
                instanceId: "a",
                sessionCount: 1,
                activeCount: 0,
                latestUpdatedAtUnixMs: 90
            ),
        ]
        #expect(WorkspaceAppearance.matching(workspaces, query: "worktrees ios").map(\.cwd) == [
            "/Volumes/dev/worktrees/ios-sim",
        ])
        #expect(WorkspaceAppearance.matching(workspaces, query: "worktrees alpha").isEmpty)
        #expect(WorkspaceAppearance.matching(workspaces, query: "   ").isEmpty)
    }

    @Test("host display title trims .local suffix safely and clearance accounts for active agent chip")
    func hostTitleAndOverlayClearance() {
        #expect(SessionListPresentation.cleanHostName("MacBook.local") == "MacBook")
        #expect(SessionListPresentation.cleanHostName(".local") == ".local")
        #expect(SessionListPresentation.cleanHostName("Prod Box") == "Prod Box")

        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: false, showsActiveAgentChip: false) == 0)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: false, showsActiveAgentChip: true) == 52)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: true, showsWorkspaceRail: false, showsActiveAgentChip: true) == 88)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: true, showsWorkspaceRail: false, showsActiveAgentChip: false) == 44)
    }

    @Test("archived control stays reachable while showsArchived is active even with zero archived count")
    func archivedControlVisibility() {
        #expect(!SessionListPresentation.showsArchivedControl(
            hostsPresentation: .noHosts,
            sessionOverlay: .content,
            showsArchived: true,
            archivedCount: 2
        ))
        #expect(SessionListPresentation.showsArchivedControl(
            hostsPresentation: .content,
            sessionOverlay: .empty,
            showsArchived: true,
            archivedCount: 0
        ))
        #expect(!SessionListPresentation.showsArchivedControl(
            hostsPresentation: .content,
            sessionOverlay: .empty,
            showsArchived: false,
            archivedCount: 2
        ))
        #expect(SessionListPresentation.showsArchivedControl(
            hostsPresentation: .content,
            sessionOverlay: .content,
            showsArchived: false,
            archivedCount: 1
        ))
    }

    // MARK: - Shared overlay rule

    @Test("rows or an inline error keep the content surface")
    func contentOutranksEmptyCopy() {
        #expect(
            SessionListPresentation.contentOutranksEmptyCopy(
                visibleRowCount: 2,
                hasInlineError: false
            )
        )
        #expect(
            SessionListPresentation.contentOutranksEmptyCopy(
                visibleRowCount: 2,
                hasInlineError: true
            )
        )
        #expect(
            SessionListPresentation.contentOutranksEmptyCopy(
                visibleRowCount: 0,
                hasInlineError: true
            )
        )
        #expect(
            !SessionListPresentation.contentOutranksEmptyCopy(
                visibleRowCount: 0,
                hasInlineError: false
            )
        )
        // Both surfaces resolve the same zero-row/error window to content.
        #expect(
            rootOverlay(
                displayState: .content,
                emptyReason: nil,
                filterActive: true,
                hasInlineError: true
            ) == .content
        )
    }

    // MARK: - Core projection through the scenario bridge

    @Test("Core projects the filtered reason for an empty Agent-filtered page")
    func coreProjectsFilteredReason() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)

        await bridge.setSessionAgentFilter("agent-missing")

        #expect(bridge.sessionList?.displayState == SessionListDisplayState.empty)
        #expect(bridge.sessionList?.emptyReason == SessionListEmptyReason.filtered)
    }

    @Test("Core projects the archived-only reason when a query matches one archived session")
    func coreProjectsArchivedOnlyReason() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)

        try await bridge.dispatch(.searchSessions(query: "Old experiment"))

        #expect(bridge.sessionList?.displayState == SessionListDisplayState.empty)
        #expect(bridge.sessionList?.emptyReason == SessionListEmptyReason.archivedOnly)
    }

    @Test("Core projects content with no emptyReason for an unfiltered populated list")
    func coreProjectsContentForPopulatedList() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)

        // The scenario has rows, so the plain result is content with no reason.
        #expect(bridge.sessionList?.displayState == SessionListDisplayState.content)
        #expect(bridge.sessionList?.emptyReason == nil)
    }

    // MARK: - Helpers

    private func rootOverlay(
        displayState: SessionListDisplayState,
        emptyReason: SessionListEmptyReason?,
        filterActive: Bool,
        isSearching: Bool = false,
        hasInlineError: Bool = false,
        rows: Int = 0
    ) -> SessionListOverlay {
        SessionListPresentation.sessionOverlayState(
            displayState: displayState,
            emptyReason: emptyReason,
            visibleRowCount: rows,
            filterActive: filterActive,
            isSearching: isSearching,
            hasInlineError: hasInlineError
        )
    }
}
