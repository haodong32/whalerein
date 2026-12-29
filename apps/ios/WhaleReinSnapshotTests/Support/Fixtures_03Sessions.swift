// Deterministic fixtures for the `03-sessions` golden-snapshot bucket.
//
// The session list, project drill-down and create sheet are Core-projection
// surfaces: every row, workspace, filter and empty reason is computed by Core's
// `SessionListStore` and rendered directly. To keep snapshots independent of a
// live Host while still exercising the real views, each test builds an
// `AppStateBridge` over the deterministic scenario/fixture backend and then
// overlays one immutable projection (`SessionListSnapshot` / `ShellSnapshot`)
// at a higher revision. Core refuses to apply older revisions, so later
// refreshes cannot overwrite the staged projection while the view renders.
//
// All timestamps are 2023-11 instants so the relative row labels fall back to an
// absolute date instead of depending on the wall clock.

import Foundation
import SwiftUI
import WhaleReinMobile

@testable import WhaleRein

@MainActor
enum SessionBucketFixtures {
    static let hostId = "host-local"
    static let otherHostId = "host-remote"
    static let hostDisplayName = "Local Host"
    /// 2023-11-14T22:13:20Z, the scenario clock base. `nonisolated` so it can
    /// be used as a default argument from the (nonisolated) initializer context.
    nonisolated static let updateBaseUnixMs: Int64 = 1_700_000_200_000

    // MARK: - Bridges

    /// Scenario bridge with the Host shell, session page and create support
    /// already published, so the rendered view performs no extra async load.
    static func scenarioBridge() async throws -> AppStateBridge {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.hostsLoadStatus = .ready
        await bridge.loadSessions(hostId: hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        return bridge
    }

    /// Fixture bridge whose sessions belong to two Agents, which makes the
    /// create sheet render its Agent selection section.
    static func multiAgentBridge() async throws -> AppStateBridge {
        let bridge = try AppStateBridge.fixture(
            """
            {
              "host_id": "host-alpha",
              "host_display_name": "Studio Mac",
              "active_session": "session-alpha",
              "now_unix_ms": 1767225600000,
              "sessions": [
                {
                  "session_id": "session-alpha",
                  "title": "Refactor the session list",
                  "cwd": "/work/alpha",
                  "created_at_unix_ms": 1700000000000,
                  "updated_at_unix_ms": 1700000200000,
                  "running": false,
                  "agent_available": true,
                  "blank": false,
                  "parent_session_id": "",
                  "origin": "local",
                  "history_cursor": "",
                  "queued_prompts": 0,
                  "archived": false,
                  "instance_id": "agent-1"
                },
                {
                  "session_id": "session-beta",
                  "title": "Port the settings screen",
                  "cwd": "/work/beta",
                  "created_at_unix_ms": 1700000000000,
                  "updated_at_unix_ms": 1700000100000,
                  "running": false,
                  "agent_available": true,
                  "blank": false,
                  "parent_session_id": "",
                  "origin": "local",
                  "history_cursor": "",
                  "queued_prompts": 0,
                  "archived": false,
                  "instance_id": "agent-2"
                }
              ]
            }
            """
        )
        bridge.hostsLoadStatus = .ready
        await bridge.loadSessions(hostId: "host-alpha")
        await bridge.loadCreateSupport(hostId: "host-alpha")
        return bridge
    }

    // MARK: - Projection overlays

    static func applyHosts(
        _ bridge: AppStateBridge,
        hosts: [HostRow],
        service: String? = nil
    ) {
        guard let shell = bridge.shell else { return }
        var updated = shell
        updated.revision = shell.revision &+ 1_000
        updated.hosts = hosts
        if let service {
            updated.service = service
            updated.serviceKind = switch service {
            case "whalerein_cloud": .cloud
            case "standalone": .standalone
            default: .unknown
            }
        }
        bridge.apply(.shell(updated))
    }

    static func applySessionList(
        _ bridge: AppStateBridge,
        hostId: String? = nil,
        displayState: SessionListDisplayState,
        rows: [SessionRow] = [],
        workspaces: [WorkspaceSummaryView] = [],
        agents: [SessionListAgentSummary] = [],
        isMultiAgent: Bool = false,
        query: String = "",
        emptyReason: SessionListEmptyReason? = nil,
        error: AppError? = nil,
        archivedCount: UInt32 = 0,
        showsArchived: Bool = false,
        agentFilter: String? = nil,
        cwdFilter: String? = nil,
        hasMore: Bool = false
    ) {
        let revision = (bridge.sessionList?.revision ?? 0) &+ 1_000
        let host = bridge.hosts.first { $0.hostId == (hostId ?? self.hostId) }
        bridge.apply(
            .sessionList(
                SessionListSnapshot(
                    revision: revision,
                    hostId: hostId ?? self.hostId,
                    displayState: displayState,
                    error: error,
                    rows: rows,
                    workspaces: workspaces,
                    agents: agents,
                    isMultiAgent: isMultiAgent,
                    agentFilter: agentFilter,
                    cwdFilter: cwdFilter,
                    showingCached: false,
                    complete: true,
                    hasMore: hasMore,
                    loadingMore: false,
                    query: query,
                    showsArchived: showsArchived,
                    archivedCount: archivedCount,
                    emptyReason: emptyReason,
                    suggestedCreateCwd: "/work",
                    createAgentId: nil,
                    createCwd: nil,
                    createCwdExplicitDefault: false,
                    agentChips: SessionProjectionFixtures.agentChips(
                        agents: agents,
                        agentFilter: agentFilter,
                        isMultiAgent: isMultiAgent
                    ),
                    projectSections: SessionProjectionFixtures.projectSections(
                        workspaces: workspaces,
                        agents: agents,
                        isMultiAgent: isMultiAgent,
                        agentFilter: agentFilter
                    ),
                    recentWorkspaces: SessionProjectionFixtures.recentWorkspaces(
                        workspaces: workspaces,
                        agents: agents
                    ),
                    connectionPresentation: SessionProjectionFixtures.connectionPresentation(
                        host: host,
                        displayState: displayState,
                        error: error,
                        showingCached: false,
                        agents: agents
                    )
                )
            )
        )
    }

    // MARK: - Row builders

    static func sessionRow(
        sessionId: String,
        title: String,
        cwd: String = "/work/alpha",
        workspaceName: String? = "alpha",
        agentName: String? = "DSH",
        status: SessionStatus = .idle,
        archived: Bool = false,
        running: Bool = false,
        agentAvailable: Bool = true,
        canFork: Bool = true,
        updatedOffset: Int64 = 0
    ) -> SessionRow {
        let updated = updateBaseUnixMs - updatedOffset
        return SessionRow(
            hostId: hostId,
            sessionId: sessionId,
            routeKey: sessionRouteKey(hostId: hostId, hostFingerprint: "", sessionId: sessionId),
            hostLabel: hostId,
            title: title,
            cwd: cwd,
            createdAtUnixMs: updated - 60_000,
            updatedAtUnixMs: updated,
            running: running,
            agentAvailable: agentAvailable,
            blank: false,
            archived: archived,
            queuedPrompts: status == .queued ? 2 : 0,
            instanceId: "agent-1",
            agentName: agentName,
            agentOrigin: "dsh",
            workspaceName: workspaceName,
            canFork: canFork,
            status: status,
            pinned: status == .running || status == .needsConfirmation
        )
    }

    static func workspace(
        cwd: String,
        name: String,
        sessionCount: UInt32 = 2,
        activeCount: UInt32 = 0,
        instanceId: String = "agent-1",
        latestUpdatedAtUnixMs: Int64 = updateBaseUnixMs
    ) -> WorkspaceSummaryView {
        WorkspaceSummaryView(
            cwd: cwd,
            name: name,
            instanceId: instanceId,
            sessionCount: sessionCount,
            activeCount: activeCount,
            latestUpdatedAtUnixMs: latestUpdatedAtUnixMs
        )
    }

    static func agent(
        agentId: String = "agent-1",
        name: String = "DSH",
        origin: String? = "dsh",
        isOnline: Bool = true,
        availability: AgentAvailability? = nil,
        needsConfirmationCount: UInt32 = 0
    ) -> SessionListAgentSummary {
        let resolvedAvailability = availability ?? (isOnline ? .online : .offline)
        return SessionListAgentSummary(
            agentId: agentId,
            name: name,
            origin: origin,
            isOnline: resolvedAvailability == .online || resolvedAvailability == .stale,
            availability: resolvedAvailability,
            needsConfirmationCount: needsConfirmationCount
        )
    }

    /// Two recent workspaces with one pinned (running) row.
    static var contentRows: [SessionRow] {
        [
            sessionRow(
                sessionId: "session-alpha",
                title: "Refactor the session list",
                status: .running,
                running: true,
                updatedOffset: 0
            ),
            sessionRow(
                sessionId: "session-beta",
                title: "Port the settings screen",
                cwd: "/work/beta",
                workspaceName: "beta",
                status: .unread,
                updatedOffset: 3_600_000
            ),
            sessionRow(
                sessionId: "session-gamma",
                title: "Audit the fork flow",
                cwd: "/work/beta",
                workspaceName: "beta",
                status: .idle,
                updatedOffset: 7_200_000
            ),
        ]
    }

    static var contentWorkspaces: [WorkspaceSummaryView] {
        [
            workspace(cwd: "/work/alpha", name: "alpha", sessionCount: 1, activeCount: 1),
            workspace(
                cwd: "/work/beta",
                name: "beta",
                sessionCount: 2,
                latestUpdatedAtUnixMs: updateBaseUnixMs - 3_600_000
            ),
        ]
    }

    static var contentAgents: [SessionListAgentSummary] {
        [agent()]
    }

    /// Shell with no Hosts, used for the host-area overlay states.
    static func hostlessBridge(_ bridge: AppStateBridge) {
        applyHosts(bridge, hosts: [])
    }

    // MARK: - View builders

    static func sessionListScreen(
        _ bridge: AppStateBridge,
        searchText: String = ""
    ) -> some View {
        // `searchText` is a `@State` property, so it is passed through the
        // synthesized memberwise initializer: assigning the wrapper before
        // installation is not honoured by the hosting controller.
        NavigationStack {
            SessionListView(
                bridge: bridge,
                cloud: nil,
                selectedId: .constant(nil),
                currentSession: nil,
                onRefresh: {},
                onSelectHost: { _ in },
                onSelect: { _ in },
                onOpenSession: { _, _ in },
                onDetails: { _ in },
                onFork: { _ in },
                onAddHost: nil,
                onSettings: {},
                searchText: searchText
            )
        }
    }

    static func projectSessionsScreen(
        _ bridge: AppStateBridge,
        hostId: String? = nil,
        project: WorkspaceSummaryView,
        agentName: String? = nil
    ) -> some View {
        NavigationStack {
            ProjectSessionsView(
                hostId: hostId ?? self.hostId,
                project: project,
                agentName: agentName,
                bridge: bridge,
                selectedId: .constant(nil),
                activeProjectScopeCwd: .constant(nil),
                onSelect: { _ in },
                onDetails: { _ in },
                onFork: { _ in },
                onCreate: {}
            )
        }
    }

    static func projectSectionsScreen(
        _ bridge: AppStateBridge,
        sections: [SessionProjectSectionView],
        canCreateEmpty: Bool = true
    ) -> some View {
        NavigationStack {
            List {
                ProjectSectionsView(
                    sections: sections,
                    bridge: bridge,
                    selectedId: .constant(nil),
                    activeProjectScopeCwd: .constant(nil),
                    hostId: hostId,
                    canCreateEmpty: canCreateEmpty,
                    onSelect: { _ in },
                    onDetails: { _ in },
                    onFork: { _ in },
                    onCreate: { _ in },
                    onCreateEmpty: {}
                )
            }
            .listStyle(.insetGrouped)
            .listSectionSpacing(.compact)
            .navigationTitle(hostDisplayName)
        }
    }

    static func createSheet(
        _ bridge: AppStateBridge,
        hostId: String,
        initialAgentId: String? = nil,
        initialCwd: String? = nil,
        rememberAgentDefault: Bool = false
    ) async -> some View {
        // The create sheet's Agent/folder selection is seeded through its
        // initializer (and Core's instance-scoped create preference for "Agent
        // Default"); its other `@State` fields are not injectable without an
        // app change. A confirmed create records the preference.
        if rememberAgentDefault {
            _ = await bridge.createSession(
                hostId: hostId,
                request: SessionCreateRequest(
                    cwd: nil,
                    workspaceId: nil,
                    agentPreset: nil,
                    preferredSessionId: nil,
                    instanceId: nil
                )
            )
        }
        return SessionCreateView(
            hostId: hostId,
            initialAgentId: initialAgentId,
            initialCwd: initialCwd,
            bridge: bridge,
            openConversation: { _, _ in }
        )
    }

    static func detailsSheet(
        _ bridge: AppStateBridge,
        hostId: String,
        sessionId: String,
        cached: Bool = false
    ) -> some View {
        SessionDetailsView(
            hostId: hostId,
            sessionId: sessionId,
            bridge: bridge,
            cached: cached
        )
    }

    // MARK: - Component surfaces

    static func rowSurface(_ row: SessionRow, multiAgent: Bool = false) -> some View {
        SessionRowCell(row: row, multiAgent: multiAgent)
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
    }

    static func badgeSurface(_ status: SessionStatus) -> some View {
        HStack {
            SessionStatusBadge(status: status)
            Spacer(minLength: 0)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(uiColor: .secondarySystemBackground))
    }

    static func projectRowSurface(_ project: WorkspaceSummaryView) -> some View {
        SessionProjectRow(project: project)
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
    }

    static func receiptSurface(
        _ status: MutationStatus,
        reasonCode: String? = nil,
        warningCode: String? = nil,
        phase: String? = nil,
        operationId: String? = nil
    ) -> some View {
        MutationReceiptView(
            status: status,
            reasonCode: reasonCode,
            warningCode: warningCode,
            phase: phase,
            operationId: operationId
        )
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(uiColor: .secondarySystemBackground))
    }
}
