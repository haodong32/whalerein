// Golden snapshots for bucket `03-sessions`: the session list, the project
// drill-down, the create/details sheets, rows/badges and mutation receipts.
//
// Every screen is the production view. Core projections (SessionListSnapshot,
// ShellSnapshot) are staged at a higher revision through `AppStateBridge.apply`
// by `SessionBucketFixtures`, so the view renders one deterministic state
// without a live Host. See `Support/Fixtures_03Sessions.swift`.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

// MARK: - Session list screen (host area + session overlay)

@MainActor
final class SessionsListSnapshots: XCTestCase {
    private func screen(_ bridge: AppStateBridge) -> some View {
        SessionBucketFixtures.sessionListScreen(bridge)
    }

    private func contentBridge() async throws -> AppStateBridge {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: SessionBucketFixtures.contentRows,
            workspaces: SessionBucketFixtures.contentWorkspaces,
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1
        )
        return bridge
    }

    // MARK: Host area
    func test_syncingInitialInventory() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .loading,
            rows: []
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "syncing",
            settle: .async(seconds: 0.4)
        )
    }


    func test_hostLoading() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.hostsLoadStatus = .loading
        SessionBucketFixtures.hostlessBridge(bridge)
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "host-loading"
        )
    }

    func test_hostFailed() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.hostsLoadStatus = .failed
        bridge.hostsLoadError = .timeout
        SessionBucketFixtures.hostlessBridge(bridge)
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "host-failed"
        )
    }

    func test_hostNoHosts() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.hostsLoadStatus = .ready
        SessionBucketFixtures.hostlessBridge(bridge)
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "host-no-hosts"
        )
    }

    // MARK: Session overlay

    func test_sessionContent() async throws {
        let bridge = try await contentBridge()
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "content"
        )
    }

    func test_sessionContentDark() async throws {
        let bridge = try await contentBridge()
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "content",
            variant: .dark
        )
    }

    func test_sessionContentIPad() async throws {
        let bridge = try await contentBridge()
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "content",
            variant: .ipad
        )
    }

    func test_sessionLoading() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(bridge, displayState: .loading)
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "loading"
        )
    }

    func test_sessionFailed() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .failed,
            error: AppError(code: .timeout, retryable: true)
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "failed",
            settle: .async(seconds: 0.25)
        )
    }

    func test_sessionEmpty() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(bridge, displayState: .empty)
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "empty",
            settle: .async(seconds: 0.25)
        )
    }

    func test_sessionFilteredEmpty() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            agents: SessionBucketFixtures.contentAgents,
            emptyReason: .filtered,
            agentFilter: "agent-1"
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "filtered-empty",
            settle: .async(seconds: 0.25)
        )
    }

    func test_sessionSearchEmpty() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            query: "snapshot",
            emptyReason: .filtered
        )
        assertSnapshotView(
            SessionBucketFixtures.sessionListScreen(bridge, searchText: "snapshot"),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "search-empty",
            settle: .async(seconds: 0.25)
        )
    }

    func test_sessionArchivedOnly() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            emptyReason: .archivedOnly,
            archivedCount: 1
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "archived-only",
            settle: .async(seconds: 0.25)
        )
    }

    func test_sessionNoEnabledAgents() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            emptyReason: .noEnabledAgents
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "no-enabled-agents",
            settle: .async(seconds: 0.25)
        )
    }

    private func manyWorkspacesList() -> [WorkspaceSummaryView] {
        let base = SessionBucketFixtures.updateBaseUnixMs
        return [
            SessionBucketFixtures.workspace(cwd: "/work/alpha", name: "alpha", sessionCount: 4, activeCount: 1, latestUpdatedAtUnixMs: base),
            SessionBucketFixtures.workspace(cwd: "/Volumes/dev/workspace/whalerein", name: "whalerein", sessionCount: 8, activeCount: 0, latestUpdatedAtUnixMs: base - 60_000),
            SessionBucketFixtures.workspace(cwd: "/work/beta", name: "beta", sessionCount: 3, activeCount: 0, latestUpdatedAtUnixMs: base - 120_000),
            SessionBucketFixtures.workspace(cwd: "/work/infra-ops", name: "infra-ops", sessionCount: 2, activeCount: 0, latestUpdatedAtUnixMs: base - 180_000),
            SessionBucketFixtures.workspace(cwd: "/Volumes/dev/worktrees/ios-sim-pool", name: "ios-sim-pool", sessionCount: 2, activeCount: 0, latestUpdatedAtUnixMs: base - 240_000),
            SessionBucketFixtures.workspace(cwd: "/work/services/billing-api", name: "billing-api", sessionCount: 3, activeCount: 0, latestUpdatedAtUnixMs: base - 300_000),
            SessionBucketFixtures.workspace(cwd: "/work/design-system", name: "design-system", sessionCount: 2, activeCount: 0, latestUpdatedAtUnixMs: base - 360_000),
            SessionBucketFixtures.workspace(cwd: "/work/relay-edge", name: "relay-edge", sessionCount: 1, activeCount: 0, latestUpdatedAtUnixMs: base - 420_000),
            SessionBucketFixtures.workspace(cwd: "/work/docs-site", name: "docs-site", sessionCount: 1, activeCount: 0, latestUpdatedAtUnixMs: base - 480_000),
            SessionBucketFixtures.workspace(cwd: "/work/mobile-sdk", name: "mobile-sdk", sessionCount: 2, activeCount: 0, latestUpdatedAtUnixMs: base - 540_000),
            SessionBucketFixtures.workspace(cwd: "/work/cli-tools", name: "cli-tools", sessionCount: 1, activeCount: 0, latestUpdatedAtUnixMs: base - 600_000),
            SessionBucketFixtures.workspace(cwd: "/work/ml-eval", name: "ml-eval", sessionCount: 1, activeCount: 0, latestUpdatedAtUnixMs: base - 660_000),
        ]
    }

    func test_sessionContentManyWorkspaces() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: SessionBucketFixtures.contentRows,
            workspaces: manyWorkspacesList(),
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "many-workspaces"
        )
    }

    func test_projectsDirectorySheet() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        let workspaces = manyWorkspacesList()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: SessionBucketFixtures.contentRows,
            workspaces: workspaces,
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1
        )
        let sheet = SessionProjectsSheetView(
            workspaces: workspaces,
            selectedCwd: "/work/alpha",
            pinnedCwds: ["/Volumes/dev/workspace/whalerein"],
            canCreate: true,
            onSelectCwd: { _ in },
            onTogglePin: { _ in },
            onCreateInWorkspace: { _ in }
        )
        assertSnapshotSheet(
            background: screen(bridge),
            sheet: sheet,
            detent: .large,
            bucket: .sessions,
            component: "session-projects-sheet",
            state: "content"
        )
    }

    func test_sessionContentNeedsConfirmation() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: [
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-approval",
                    title: "Fix OAuth token refresh race",
                    status: .needsConfirmation
                ),
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-running",
                    title: "Refactor the session list",
                    status: .running,
                    running: true
                ),
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-unread",
                    title: "Port the settings screen",
                    cwd: "/work/beta",
                    workspaceName: "beta",
                    status: .unread,
                    updatedOffset: 1_800_000
                ),
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-idle",
                    title: "Audit the fork flow",
                    cwd: "/work/beta",
                    workspaceName: "beta",
                    updatedOffset: 3_600_000
                ),
            ],
            workspaces: SessionBucketFixtures.contentWorkspaces,
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "session-list",
            state: "needs-confirmation"
        )
    }
}

// MARK: - Project drill-down

@MainActor
final class SessionsProjectDrilldownSnapshots: XCTestCase {
    private func contentBridge() async throws -> AppStateBridge {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        let project = SessionBucketFixtures.workspace(cwd: "/work/alpha", name: "alpha")
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: [
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-alpha",
                    title: "Refactor the session list",
                    status: .running,
                    running: true
                ),
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-gamma",
                    title: "Audit the fork flow",
                    updatedOffset: 3_600_000
                ),
            ],
            workspaces: [project],
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1,
            cwdFilter: project.cwd
        )
        return bridge
    }

    private var project: WorkspaceSummaryView {
        SessionBucketFixtures.workspace(cwd: "/work/alpha", name: "alpha")
    }

    private func screen(_ bridge: AppStateBridge) -> some View {
        SessionBucketFixtures.projectSessionsScreen(
            bridge,
            project: project,
            agentName: "DSH"
        )
    }

    func test_content() async throws {
        let bridge = try await contentBridge()
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "content"
        )
    }

    func test_loading() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .loading,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "loading"
        )
    }

    func test_failed() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .failed,
            error: AppError(code: .hostOffline, retryable: true),
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "failed"
        )
    }

    func test_stale() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        // Core's list belongs to another Host while this fixed-Host drill-down
        // is on screen. An empty `hostId` keeps `activate()` from dispatching a
        // re-scope, so only the stale overlay is rendered.
        SessionBucketFixtures.applySessionList(
            bridge,
            hostId: SessionBucketFixtures.otherHostId,
            displayState: .content,
            emptyReason: nil,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            SessionBucketFixtures.projectSessionsScreen(
                bridge,
                hostId: "",
                project: project,
                agentName: "DSH"
            ),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "stale"
        )
    }

    func test_projectEmpty() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "project-empty"
        )
    }

    func test_filteredEmpty() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            emptyReason: .filtered,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "filtered-empty"
        )
    }

    func test_archivedOnly() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            emptyReason: .archivedOnly,
            archivedCount: 2,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "archived-only"
        )
    }

    func test_noEnabledAgents() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .empty,
            emptyReason: .noEnabledAgents,
            cwdFilter: project.cwd
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .sessions,
            kind: .screen,
            component: "project-sessions",
            state: "no-enabled-agents"
        )
    }
}

// MARK: - Root list, Projects mode

@MainActor
final class SessionsProjectsModeSnapshots: XCTestCase {
    func test_projectsContent() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        let workspaces = SessionBucketFixtures.contentWorkspaces
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: SessionBucketFixtures.contentRows,
            workspaces: workspaces,
            agents: SessionBucketFixtures.contentAgents,
            archivedCount: 1
        )
        let sections = [
            SessionProjectSectionView(id: "projects.all", agent: nil, projects: workspaces)
        ]
        assertSnapshotView(
            SessionBucketFixtures.projectSectionsScreen(bridge, sections: sections),
            bucket: .sessions,
            kind: .screen,
            component: "session-list-projects",
            state: "content"
        )
    }

    func test_sessionsWithoutProjects() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        // Sessions exist on the Host but none carries a working directory, so
        // Core projects no project rows.
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: [
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-no-cwd",
                    title: "Scratch session",
                    cwd: "",
                    workspaceName: nil
                )
            ]
        )
        assertSnapshotView(
            SessionBucketFixtures.projectSectionsScreen(bridge, sections: []),
            bucket: .sessions,
            kind: .screen,
            component: "session-list-projects",
            state: "sessions-without-projects"
        )
    }

    func test_noSessions() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        SessionBucketFixtures.applySessionList(bridge, displayState: .content)
        assertSnapshotView(
            SessionBucketFixtures.projectSectionsScreen(bridge, sections: []),
            bucket: .sessions,
            kind: .screen,
            component: "session-list-projects",
            state: "no-sessions"
        )
    }
}

// MARK: - Create sheet

@MainActor
final class SessionsCreateSnapshots: XCTestCase {
    func test_agentSelection() async throws {
        let bridge = try await SessionBucketFixtures.multiAgentBridge()
        let sheet = await SessionBucketFixtures.createSheet(
            bridge,
            hostId: "host-alpha",
            initialAgentId: "agent-1",
            rememberAgentDefault: true
        )
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: sheet,
            detent: .medium,
            bucket: .sessions,
            component: "session-create",
            state: "agent-selection"
        )
    }

    func test_directoryRecent() async throws {
        let bridge = try await SessionBucketFixtures.multiAgentBridge()
        let sheet = await SessionBucketFixtures.createSheet(
            bridge,
            hostId: "host-alpha",
            initialAgentId: "agent-1",
            initialCwd: "/work/alpha"
        )
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: sheet,
            detent: .medium,
            bucket: .sessions,
            component: "session-create",
            state: "directory-recent"
        )
    }

    func test_directoryCustom() async throws {
        let bridge = try await SessionBucketFixtures.multiAgentBridge()
        let sheet = await SessionBucketFixtures.createSheet(
            bridge,
            hostId: "host-alpha",
            initialAgentId: "agent-2",
            initialCwd: "/mnt/scratch/whalerein-session"
        )
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: sheet,
            detent: .medium,
            bucket: .sessions,
            component: "session-create",
            state: "directory-custom"
        )
    }
}

// MARK: - Session details sheet

@MainActor
final class SessionsDetailsSnapshots: XCTestCase {
    private func detailsBridge(status: SessionStatus, running: Bool) async throws -> AppStateBridge {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        await bridge.loadSessionDetails(
            hostId: SessionBucketFixtures.hostId, sessionId: "session-a"
        )
        await bridge.loadSessionModel(
            hostId: SessionBucketFixtures.hostId, sessionId: "session-a"
        )
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: [
                SessionBucketFixtures.sessionRow(
                    sessionId: "session-alpha",
                    title: "Refactor the session list",
                    status: status,
                    running: running
                )
            ],
            agents: SessionBucketFixtures.contentAgents
        )
        return bridge
    }

    func test_overviewIdle() async throws {
        // The detail projection is loaded for Core's scenario session; the row
        // overlay only supplies the status badge text.
        let bridge = try await detailsBridge(status: .idle, running: false)
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: SessionBucketFixtures.detailsSheet(
                bridge,
                hostId: SessionBucketFixtures.hostId,
                sessionId: "session-a"
            ),
            detent: .large,
            bucket: .sessions,
            component: "session-details",
            state: "overview-idle"
        )
    }

    func test_overviewRunning() async throws {
        let bridge = try await detailsBridge(status: .running, running: true)
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: SessionBucketFixtures.detailsSheet(
                bridge,
                hostId: SessionBucketFixtures.hostId,
                sessionId: "session-a"
            ),
            detent: .large,
            bucket: .sessions,
            component: "session-details",
            state: "overview-running"
        )
    }

    func test_overviewCached() async throws {
        let bridge = try await detailsBridge(status: .needsConfirmation, running: false)
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: SessionBucketFixtures.detailsSheet(
                bridge,
                hostId: SessionBucketFixtures.hostId,
                sessionId: "session-a",
                cached: true
            ),
            detent: .large,
            bucket: .sessions,
            component: "session-details",
            state: "overview-cached"
        )
    }
}

// MARK: - Session row components

@MainActor
final class SessionsRowSnapshots: XCTestCase {
    private static let canvas = CGSize(width: 393, height: 92)

    private func row(_ status: SessionStatus, archived: Bool = false) -> SessionRow {
        SessionBucketFixtures.sessionRow(
            sessionId: "session-row",
            title: "Refactor the session list",
            status: status,
            archived: archived,
            running: status == .running
        )
    }

    func test_needsConfirmation() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.needsConfirmation)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "needs-confirmation",
            canvas: Self.canvas
        )
    }

    func test_running() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.running)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "running",
            canvas: Self.canvas
        )
    }

    func test_queued() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.queued)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "queued",
            canvas: Self.canvas
        )
    }

    func test_unread() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.unread)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "unread",
            canvas: Self.canvas
        )
    }

    func test_idle() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.idle)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "idle",
            canvas: Self.canvas
        )
    }

    func test_archived() {
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row(.idle, archived: true)),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "archived",
            canvas: Self.canvas
        )
    }

    func test_selected() {
        // List selection chrome belongs to the container, not the cell: the
        // row is rendered through a `List` with a non-nil selection binding.
        // The platform selection tint is not drawn in the offscreen snapshot
        // window (see the bucket report's known gaps).
        let row = SessionBucketFixtures.sessionRow(
            sessionId: "session-selected",
            title: "Refactor the session list"
        )
        let list = NavigationStack {
            List(selection: .constant(row.sessionId as String?)) {
                SessionRowCell(row: row)
                    .tag(row.sessionId)
            }
            .listStyle(.insetGrouped)
        }
        assertSnapshotView(
            list,
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "selected",
            canvas: CGSize(width: 393, height: 140)
        )
    }

    func test_longTitle() {
        let row = SessionBucketFixtures.sessionRow(
            sessionId: "session-long-title",
            title: "Reconcile the golden snapshot baselines for every client surface after the bridge contract change",
            status: .unread
        )
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "long-title",
            canvas: Self.canvas
        )
    }

    func test_multiAgentContext() {
        let row = SessionBucketFixtures.sessionRow(
            sessionId: "session-context",
            title: "Port the settings screen",
            cwd: "/work/beta",
            workspaceName: "beta",
            status: .running,
            running: true
        )
        assertSnapshotView(
            SessionBucketFixtures.rowSurface(row, multiAgent: true),
            bucket: .sessions,
            kind: .component,
            component: "session-row",
            state: "multi-agent-context",
            canvas: Self.canvas
        )
    }
}

// MARK: - Status badges

@MainActor
final class SessionsStatusBadgeSnapshots: XCTestCase {
    private static let canvas = CGSize(width: 240, height: 56)

    func test_needsConfirmation() {
        assertSnapshotView(
            SessionBucketFixtures.badgeSurface(.needsConfirmation),
            bucket: .sessions,
            kind: .component,
            component: "session-status-badge",
            state: "needs-confirmation",
            canvas: Self.canvas
        )
    }

    func test_running() {
        assertSnapshotView(
            SessionBucketFixtures.badgeSurface(.running),
            bucket: .sessions,
            kind: .component,
            component: "session-status-badge",
            state: "running",
            canvas: Self.canvas
        )
    }

    func test_queued() {
        assertSnapshotView(
            SessionBucketFixtures.badgeSurface(.queued),
            bucket: .sessions,
            kind: .component,
            component: "session-status-badge",
            state: "queued",
            canvas: Self.canvas
        )
    }

    func test_unread() {
        assertSnapshotView(
            SessionBucketFixtures.badgeSurface(.unread),
            bucket: .sessions,
            kind: .component,
            component: "session-status-badge",
            state: "unread",
            canvas: Self.canvas
        )
    }
}

// MARK: - Project rows

@MainActor
final class SessionsProjectRowSnapshots: XCTestCase {
    private static let canvas = CGSize(width: 393, height: 96)

    func test_content() {
        let project = SessionBucketFixtures.workspace(
            cwd: "/Users/haodong/workspace/worktrees/whalerein-golden-snapshots",
            name: "whalerein-golden-snapshots"
        )
        assertSnapshotView(
            SessionBucketFixtures.projectRowSurface(project),
            bucket: .sessions,
            kind: .component,
            component: "session-project-row",
            state: "content",
            canvas: Self.canvas
        )
    }

    func test_active() {
        let project = SessionBucketFixtures.workspace(
            cwd: "/work/alpha",
            name: "alpha",
            sessionCount: 3,
            activeCount: 1
        )
        assertSnapshotView(
            SessionBucketFixtures.projectRowSurface(project),
            bucket: .sessions,
            kind: .component,
            component: "session-project-row",
            state: "active",
            canvas: Self.canvas
        )
    }
}

// MARK: - Mutation receipts

@MainActor
final class SessionsMutationReceiptSnapshots: XCTestCase {
    private static let canvas = CGSize(width: 393, height: 132)

    func test_submitting() {
        assertSnapshotView(
            SessionBucketFixtures.receiptSurface(
                .submitting,
                phase: "submitted",
                operationId: "op-0000000001"
            ),
            bucket: .sessions,
            kind: .component,
            component: "mutation-receipt",
            state: "submitting",
            canvas: Self.canvas
        )
    }

    func test_confirmed() {
        assertSnapshotView(
            SessionBucketFixtures.receiptSurface(
                .confirmed,
                operationId: "op-0000000002"
            ),
            bucket: .sessions,
            kind: .component,
            component: "mutation-receipt",
            state: "confirmed",
            canvas: Self.canvas
        )
    }

    func test_uncertain() {
        assertSnapshotView(
            SessionBucketFixtures.receiptSurface(
                .uncertain,
                reasonCode: "unknown_result",
                warningCode: "retry_may_duplicate",
                phase: "submitted",
                operationId: "op-0000000003"
            ),
            bucket: .sessions,
            kind: .component,
            component: "mutation-receipt",
            state: "uncertain",
            canvas: Self.canvas
        )
    }

    func test_failed() {
        assertSnapshotView(
            SessionBucketFixtures.receiptSurface(
                .failed,
                reasonCode: "host_offline"
            ),
            bucket: .sessions,
            kind: .component,
            component: "mutation-receipt",
            state: "failed",
            canvas: Self.canvas
        )
    }
}

// MARK: - Host Agents status sheet

@MainActor
final class HostAgentsSheetSnapshots: XCTestCase {
    func test_allStates() async throws {
        let bridge = try await SessionBucketFixtures.scenarioBridge()
        let agents = [
            SessionBucketFixtures.agent(
                agentId: "agent-dsh",
                name: "DSH · web",
                origin: "dsh",
                availability: .online
            ),
            SessionBucketFixtures.agent(
                agentId: "agent-conflict",
                name: "DSH · work",
                origin: "dsh",
                availability: .unavailable
            ),
            SessionBucketFixtures.agent(
                agentId: "agent-codex",
                name: "Codex",
                origin: "codex",
                availability: .offline
            ),
            SessionBucketFixtures.agent(
                agentId: "agent-disabled",
                name: "DSH · local",
                origin: "dsh",
                availability: .disabled
            ),
        ]
        SessionBucketFixtures.applySessionList(
            bridge,
            displayState: .content,
            rows: SessionBucketFixtures.contentRows,
            workspaces: SessionBucketFixtures.contentWorkspaces,
            agents: agents
        )
        assertSnapshotSheet(
            background: SessionBucketFixtures.sessionListScreen(bridge),
            sheet: HostAgentsSheetView(hostName: "MacBook Pro", agents: agents),
            detent: .medium,
            bucket: .sessions,
            component: "host-agents",
            state: "all-states"
        )
    }
}
