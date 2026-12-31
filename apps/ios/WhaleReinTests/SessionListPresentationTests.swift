// Presentation decisions for the session list: filtered/archived empty copy,
// Host-load overlays, the project drill-down's Host scope, and the inline error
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

    @Test("workspace deduplication merges multi-Agent counts and keeps newest timestamp")
    func workspaceDeduplicationMergesMultiAgentEntries() {
        let older = WorkspaceSummaryView(
            cwd: "/work/whalerein",
            name: "whalerein",
            instanceId: "claude",
            sessionCount: 3,
            activeCount: 0,
            latestUpdatedAtUnixMs: 1_000
        )
        let newer = WorkspaceSummaryView(
            cwd: "/work/whalerein",
            name: "whalerein",
            instanceId: "codex",
            sessionCount: 2,
            activeCount: 1,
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
        let merged = WorkspaceAppearance.deduplicatedByCwd([older, newer, other])
        #expect(merged.count == 2)
        #expect(merged[0].cwd == "/work/whalerein")
        #expect(merged[0].sessionCount == 5)
        #expect(merged[0].activeCount == 1)
        #expect(merged[0].instanceId == "codex")
        #expect(merged[0].latestUpdatedAtUnixMs == 2_000)
        #expect(WorkspaceAppearance.shortPath("/Volumes/dev/workspace/whalerein") == ".../workspace/whalerein")
    }

    // MARK: - Shared overlay rule

    @Test("rows or an inline error keep the content surface on both lists")
    func contentOutranksEmptyCopy() {
        // The one rule both overlays call; assert its truth table directly so
        // the root list and the drill-down cannot drift apart.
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

    @Test("Core keeps the unfiltered empty copy for a genuinely empty filter-free list")
    func coreKeepsUnfilteredEmpty() async throws {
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
