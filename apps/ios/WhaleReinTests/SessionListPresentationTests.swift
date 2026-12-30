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

    // MARK: - Project drill-down

    @Test("a Host switch makes a fixed-Host drill-down stale, not loading")
    func projectHostScope() {
        #expect(
            ProjectSessionsView.hostScope(
                listHostId: "host-a",
                projectHostId: "host-a",
                hostExists: true
            )
                == .current
        )
        #expect(
            ProjectSessionsView.hostScope(
                listHostId: "",
                projectHostId: "host-a",
                hostExists: true
            )
                == .awaitingLoad
        )
        #expect(
            ProjectSessionsView.hostScope(
                listHostId: "host-b",
                projectHostId: "host-a",
                hostExists: true
            )
                == .stale
        )
        // An identity reset clears the list Host. When this project's Host is
        // gone too, no load will ever scope the list to it: stale (retry/back),
        // not an endless first-load spinner.
        #expect(
            ProjectSessionsView.hostScope(
                listHostId: "",
                projectHostId: "host-a",
                hostExists: false
            )
                == .stale
        )
        #expect(
            projectOverlay(hostScope: .stale, displayState: .loading) == .stale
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

    @Test("project drill-down keeps no-enabled-Agents guidance instead of claiming an empty project")
    func projectNoEnabledAgentsOverlay() {
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .empty,
                emptyReason: .noEnabledAgents
            ) == .noEnabledAgents
        )
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .content,
                emptyReason: .noEnabledAgents,
                rows: 0
            ) == .noEnabledAgents
        )
    }

    @Test("the project drill-down owns the archived visibility control")
    func projectArchivedControl() {
        #expect(
            !ProjectSessionsView.showsArchivedControl(archivedCount: 0, showsArchived: false)
        )
        #expect(
            ProjectSessionsView.showsArchivedControl(archivedCount: 2, showsArchived: false)
        )
        // Revealing archived rows from the drill-down needs a matching hide
        // affordance on the same screen.
        #expect(
            ProjectSessionsView.showsArchivedControl(archivedCount: 0, showsArchived: true)
        )
    }

    @Test("Projects-mode empty copy accounts for sessions without a working directory")
    func projectsEmptyPresentation() {
        // A truly empty Host.
        #expect(
            ProjectSectionsView.emptyPresentation(filterActive: false, sessionsExist: false)
                == .noSessions
        )
        // A filter that hides every project.
        #expect(
            ProjectSectionsView.emptyPresentation(filterActive: true, sessionsExist: false)
                == .filteredEmpty
        )
        // Sessions exist but Core projects no project for them (blank cwd), so
        // "no sessions match" would contradict the visible Recent list.
        #expect(
            ProjectSectionsView.emptyPresentation(filterActive: false, sessionsExist: true)
                == .sessionsWithoutProjects
        )
        #expect(
            ProjectSectionsView.emptyPresentation(filterActive: true, sessionsExist: true)
                == .sessionsWithoutProjects
        )
    }

    @Test("the root clears only a project scope that no drill-down owns")
    func strayProjectScopeCleanup() {
        // A late scope from a popped drill-down is stray.
        #expect(
            SessionListPresentation.shouldClearProjectScope(
                cwdFilter: "/work/alpha",
                activeProjectScopeCwd: nil,
                listHostId: "host-a",
                rootHostId: "host-a"
            )
        )
        // The live drill-down owns its scope.
        #expect(
            !SessionListPresentation.shouldClearProjectScope(
                cwdFilter: "/work/alpha",
                activeProjectScopeCwd: "/work/alpha",
                listHostId: "host-a",
                rootHostId: "host-a"
            )
        )
        // Nothing to clear without a scope.
        #expect(
            !SessionListPresentation.shouldClearProjectScope(
                cwdFilter: nil,
                activeProjectScopeCwd: nil,
                listHostId: "host-a",
                rootHostId: "host-a"
            )
        )
        // A Host-scoped list for another Host must not clear its scope.
        #expect(
            !SessionListPresentation.shouldClearProjectScope(
                cwdFilter: "/work/alpha",
                activeProjectScopeCwd: nil,
                listHostId: "host-b",
                rootHostId: "host-a"
            )
        )
        // Without a selected Host the root has no authoritative target.
        #expect(
            !SessionListPresentation.shouldClearProjectScope(
                cwdFilter: "/work/alpha",
                activeProjectScopeCwd: nil,
                listHostId: "host-a",
                rootHostId: nil
            )
        )
    }

    @Test("project overlays prefer stale scope and the inline error over empty copy")
    func projectOverlayPrecedence() {
        #expect(
            projectOverlay(hostScope: .current, displayState: .empty, emptyReason: nil)
                == .projectEmpty
        )
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .empty,
                emptyReason: .filtered,
                filterActive: true
            ) == .filteredEmpty
        )
        #expect(
            projectOverlay(hostScope: .current, displayState: .empty, emptyReason: .archivedOnly)
                == .archivedOnly
        )
        #expect(
            projectOverlay(hostScope: .current, displayState: .content, rows: 2) == .content
        )
        // A filtered zero-row window keeps the existing filter copy...
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .content,
                filterActive: true
            ) == .filteredEmpty
        )
        // ...unless the inline refresh error row is the only actionable surface.
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .content,
                filterActive: true,
                hasInlineError: true
            ) == .content
        )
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
        #expect(
            projectOverlay(
                hostScope: .current,
                displayState: .content,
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

    private func projectOverlay(
        hostScope: ProjectHostScope,
        displayState: SessionListDisplayState,
        emptyReason: SessionListEmptyReason? = nil,
        rows: Int = 0,
        filterActive: Bool = false,
        hasInlineError: Bool = false
    ) -> ProjectSessionsOverlay {
        ProjectSessionsView.overlayState(
            hostScope: hostScope,
            displayState: displayState,
            emptyReason: emptyReason,
            visibleRowCount: rows,
            filterActive: filterActive,
            hasInlineError: hasInlineError
        )
    }
}
