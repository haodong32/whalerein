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
        #expect(WorkspaceAppearance.projectsPathLabel("/Volumes/dev/workspace/whalerein") == "/Volumes/dev/workspace/whalerein")
        #expect(WorkspaceAppearance.projectsPathLabel("/work/alpha") == "/work/alpha")
        #expect(WorkspaceAppearance.projectsPathLabel(#"C:\Users\dev\repo"#) == #"C:\Users\dev\repo"#)
        #expect(WorkspaceAppearance.projectsPathLabel("/") == "/")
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

    // MARK: - Workspace rail pin slots (BUG-010)

    private func railWorkspaces(active: Set<Int> = [], count: Int = 12) -> [WorkspaceSummaryView] {
        (1...count).map { index in
            WorkspaceSummaryView(
                cwd: "/work/p\(String(format: "%02d", index))",
                name: "p\(String(format: "%02d", index))",
                instanceId: "agent-1",
                sessionCount: 1,
                activeCount: active.contains(index) ? 1 : 0,
                latestUpdatedAtUnixMs: Int64(1000 - index)
            )
        }
    }

    private func railCwds(_ indices: ClosedRange<Int>) -> Set<String> {
        Set(indices.map { "/work/p\(String(format: "%02d", $0))" })
    }

    private func railCwd(_ index: Int) -> String {
        "/work/p\(String(format: "%02d", index))"
    }

    @Test("five pins plus an active unpinned workspace keeps every pinned pill in the rail")
    func railSliceKeepsPinsWhenActiveUnpinnedWouldFillCap() {
        let slice = WorkspaceAppearance.railSlice(
            from: railWorkspaces(active: [6], count: 6),
            selectedCwd: nil,
            pinnedCwds: railCwds(1...5)
        )
        // Pins get guaranteed slots; the active unpinned workspace takes the
        // remaining slot under the raised cap instead of evicting a pin.
        #expect(slice.railLimit == 6)
        #expect(slice.displayed.map(\.cwd) == [
            railCwd(6),
            railCwd(1), railCwd(2), railCwd(3), railCwd(4), railCwd(5),
        ])
        #expect(!slice.showsDirectoryAnchor)
    }

    @Test("one pin plus five active unpinned workspaces keeps the pin in the rail")
    func railSliceKeepsSinglePinAmongManyActive() {
        let slice = WorkspaceAppearance.railSlice(
            from: railWorkspaces(active: [1, 2, 3, 4, 6], count: 6),
            selectedCwd: nil,
            pinnedCwds: [railCwd(5)]
        )
        // Active workspaces stay in display order ahead of the idle pin, and
        // the cap grows so neither the pin nor an active workspace is dropped.
        #expect(slice.railLimit == 6)
        #expect(slice.displayed.map(\.cwd) == [
            railCwd(1), railCwd(2), railCwd(3), railCwd(4), railCwd(6), railCwd(5),
        ])
        #expect(!slice.showsDirectoryAnchor)
    }

    @Test("pins filling the cap are all kept and evict the active unpinned workspace")
    func railSlicePinsAtCapKeepPinnedSlots() {
        let atCap = WorkspaceAppearance.railSlice(
            from: railWorkspaces(active: [11], count: 11),
            selectedCwd: nil,
            pinnedCwds: railCwds(1...10)
        )
        #expect(atCap.railLimit == 10)
        #expect(atCap.displayed.map(\.cwd) == (1...10).map(railCwd))
        #expect(atCap.showsDirectoryAnchor)

        // More pins than the cap: only the highest-ranked (most recent) pins
        // fit, and the cap is fully reserved for them.
        let overCap = WorkspaceAppearance.railSlice(
            from: railWorkspaces(active: [13], count: 13),
            selectedCwd: nil,
            pinnedCwds: railCwds(1...12)
        )
        #expect(overCap.railLimit == 10)
        #expect(overCap.displayed.map(\.cwd) == (1...10).map(railCwd))
        #expect(overCap.showsDirectoryAnchor)
    }

    @Test("without active workspaces pins still lead and recency fills the default rail")
    func railSliceWithoutActiveKeepsPinOrderAndRecentFill() {
        let slice = WorkspaceAppearance.railSlice(
            from: railWorkspaces(count: 8),
            selectedCwd: nil,
            pinnedCwds: [railCwd(7), railCwd(2), railCwd(5)]
        )
        #expect(slice.railLimit == 5)
        #expect(slice.displayed.map(\.cwd) == [
            railCwd(2), railCwd(5), railCwd(7), railCwd(1), railCwd(3),
        ])
        #expect(slice.showsDirectoryAnchor)
    }

    @Test("cold-selection promotion evicts an unpinned slot before any pinned workspace")
    func railSliceColdSelectionPreservesPinnedSlots() {
        let slice = WorkspaceAppearance.railSlice(
            from: railWorkspaces(active: [6], count: 12),
            selectedCwd: railCwd(12),
            pinnedCwds: railCwds(1...5)
        )
        #expect(slice.railLimit == 6)
        #expect(slice.coldSelectedCwd == railCwd(12))
        #expect(slice.displayed.map(\.cwd) == [
            railCwd(12),
            railCwd(1), railCwd(2), railCwd(3), railCwd(4), railCwd(5),
        ])
    }

    @Test("cold selection at a fully pinned cap drops only the lowest-ranked pin")
    func railSliceColdSelectionAtFullyPinnedCap() {
        let slice = WorkspaceAppearance.railSlice(
            from: railWorkspaces(count: 11),
            selectedCwd: railCwd(11),
            pinnedCwds: railCwds(1...10)
        )
        #expect(slice.railLimit == 10)
        #expect(slice.coldSelectedCwd == railCwd(11))
        #expect(slice.displayed.map(\.cwd) == [
            railCwd(11),
            railCwd(1), railCwd(2), railCwd(3), railCwd(4),
            railCwd(5), railCwd(6), railCwd(7), railCwd(8), railCwd(9),
        ])
    }

    @Test("host display title trims .local suffix safely and clearance accounts for scope row")
    func hostTitleAndOverlayClearance() {
        #expect(SessionListPresentation.cleanHostName("MacBook.local") == "MacBook")
        #expect(SessionListPresentation.cleanHostName(".local") == ".local")
        #expect(SessionListPresentation.cleanHostName("Prod Box") == "Prod Box")

        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: false, showsAgentSwitcher: false) == 0)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: false, showsAgentSwitcher: true) == 44)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: true, showsWorkspaceRail: false, showsAgentSwitcher: true) == 44)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: true, showsAgentSwitcher: true) == 92)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: true, showsWorkspaceRail: true, showsAgentSwitcher: true) == 92)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: true, showsWorkspaceRail: false, showsAgentSwitcher: false) == 44)
        #expect(SessionListPresentation.overlayTopClearance(showsAgentsAttention: false, showsWorkspaceRail: true, showsAgentSwitcher: false) == 52)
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

/// S5 / BUG-107: the Projects sheet must not pre-shorten a cwd and then
/// truncate it a second time in the compressed row. The label helper returns
/// the full path so SwiftUI owns exactly one truncation layer.
@Suite("Projects sheet path labels")
struct ProjectsPathLabelTests {
    @Test("long and nested POSIX cwds keep their full parent and leaf")
    func fullPosixPathsStayIntact() {
        let cases = [
            "/Volumes/dev/workspace/whalerein",
            "/Volumes/dev/worktrees/ios-sim-pool",
            "/Volumes/dev/worktrees/worktree-a",
            "/Volumes/dev/worktrees/worktree-b",
            "/work/services/billing-api",
            "/work/services/nested/deep/service",
        ]
        for raw in cases {
            let label = WorkspaceAppearance.projectsPathLabel(raw)
            #expect(label == raw, "no pre-truncation for \(raw)")
            #expect(!label.contains("..."), "ASCII ellipsis must not be pre-baked into \(label)")
            #expect(!label.contains("…"), "Unicode ellipsis must not be pre-baked into \(label)")
        }
    }

    @Test("worktree siblings and nested service paths remain distinguishable")
    func worktreesAndNestedServicesStayDistinguishable() {
        let worktreeA = WorkspaceAppearance.projectsPathLabel("/Volumes/dev/worktrees/worktree-a")
        let worktreeB = WorkspaceAppearance.projectsPathLabel("/Volumes/dev/worktrees/worktree-b")
        #expect(worktreeA != worktreeB)
        #expect(worktreeA.hasSuffix("/worktrees/worktree-a"))
        #expect(worktreeB.hasSuffix("/worktrees/worktree-b"))

        let billing = WorkspaceAppearance.projectsPathLabel("/work/services/billing-api")
        let design = WorkspaceAppearance.projectsPathLabel("/work/design-system")
        let nested = WorkspaceAppearance.projectsPathLabel("/work/services/nested/deep/service")
        #expect(billing.hasSuffix("/services/billing-api"))
        #expect(design.hasSuffix("/design-system"))
        #expect(nested.hasSuffix("/services/nested/deep/service"))
        #expect(Set([billing, design, nested]).count == 3)
    }

    @Test("short paths, roots, Windows drives and UNC paths pass through unchanged")
    func shortAndForeignPathsPassThrough() {
        let cases: [(String, String)] = [
            ("/work/alpha", "/work/alpha"),
            ("/work", "/work"),
            ("/", "/"),
            (#"C:\Users\dev\repo"#, #"C:\Users\dev\repo"#),
            (#"C:\"#, #"C:\"#),
            (#"C:\work\deep\service"#, #"C:\work\deep\service"#),
            (#"\\fileserver\share\team\repo"#, #"\\fileserver\share\team\repo"#),
            ("", ""),
        ]
        for (raw, expected) in cases {
            #expect(WorkspaceAppearance.projectsPathLabel(raw) == expected, "\(raw)")
        }
    }
}

/// S6 / BUG-108: a healthy, confirmed-empty session list is not a failure.
/// Retry belongs to offline/unknown Hosts; an online Host offers creation when
/// create support is ready and no failure-styled main action otherwise.
@Suite("Session empty state actions")
@MainActor
struct SessionEmptyStateActionTests {
    @Test("healthy online empty list offers only New Session when creation is available")
    func healthyEmptyOffersOnlyCreation() {
        let actions = SessionListPresentation.emptyStateActions(
            hostIsOnline: true,
            canCreateSession: true
        )
        #expect(actions == [.create])
        #expect(!actions.contains(.retry))
    }

    @Test("healthy online empty list without create support does not promote Retry")
    func healthyEmptyWithoutCreateHasNoRetry() {
        let actions = SessionListPresentation.emptyStateActions(
            hostIsOnline: true,
            canCreateSession: false
        )
        #expect(actions.isEmpty)
        #expect(!actions.contains(.retry))
    }

    @Test("an offline or unknown Host keeps Retry as the empty-list recovery action")
    func offlineEmptyKeepsRetry() {
        #expect(
            SessionListPresentation.emptyStateActions(
                hostIsOnline: false,
                canCreateSession: true
            ) == [.retry]
        )
        #expect(
            SessionListPresentation.emptyStateActions(
                hostIsOnline: false,
                canCreateSession: false
            ) == [.retry]
        )
    }

    @Test("only a confirmed empty result maps to the healthy empty overlay; failures keep their own state")
    func stateMatrixSeparatesHealthyEmptyFromFailure() {
        #expect(
            SessionListPresentation.sessionOverlayState(
                displayState: .empty,
                emptyReason: nil,
                visibleRowCount: 0,
                filterActive: false,
                isSearching: false,
                hasInlineError: false
            ) == .empty
        )
        #expect(
            SessionListPresentation.sessionOverlayState(
                displayState: .failed,
                emptyReason: nil,
                visibleRowCount: 0,
                filterActive: false,
                isSearching: false,
                hasInlineError: false
            ) == .failed
        )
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
}
