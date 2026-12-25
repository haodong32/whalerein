// Test-support mirrors of Core's session-list display projection.
//
// The golden suites stage an arbitrary `SessionListSnapshot` over a scenario
// bridge so each state renders deterministically without a live Host. Core owns
// the projection (pinned rows, Agent chips, project sections, recent
// workspaces, the connection badge), so the staged snapshot has to carry the
// values Core would project for the same inputs. Production views never derive
// these; they read the snapshot.

import Foundation
import WhaleReinMobile

@testable import WhaleRein

@MainActor
enum SessionProjectionFixtures {
    static let allAgentChipId = "sessions.filter.all"
    static let projectsAllSectionId = "projects.all"
    static let projectsOtherSectionId = "projects.other"
    static let recentWorkspaceLimit = 8

    static func agentChips(
        agents: [SessionListAgentSummary],
        agentFilter: String?,
        isMultiAgent: Bool
    ) -> [SessionAgentChipView] {
        guard isMultiAgent, !agents.isEmpty else { return [] }
        var chips: [SessionAgentChipView] = [
            SessionAgentChipView(
                id: allAgentChipId,
                title: nil,
                isOnline: agents.contains(where: \.isOnline),
                needsAttention: false,
                isSelected: agentFilter == nil,
                isAll: true
            )
        ]
        chips.append(contentsOf: agents.map { agent in
            SessionAgentChipView(
                id: agent.agentId,
                title: agent.name,
                isOnline: agent.isOnline,
                needsAttention: agentFilter != agent.agentId
                    && agent.needsConfirmationCount > 0,
                isSelected: agentFilter == agent.agentId,
                isAll: false
            )
        })
        return chips
    }

    static func projectSections(
        workspaces: [WorkspaceSummaryView],
        agents: [SessionListAgentSummary],
        isMultiAgent: Bool,
        agentFilter: String?
    ) -> [SessionProjectSectionView] {
        guard isMultiAgent, agentFilter == nil, !agents.isEmpty else {
            return [
                SessionProjectSectionView(
                    id: projectsAllSectionId,
                    agent: nil,
                    projects: workspaces
                )
            ]
        }
        var sections = agents.compactMap { agent -> SessionProjectSectionView? in
            let projects = workspaces.filter { $0.instanceId == agent.agentId }
            guard !projects.isEmpty else { return nil }
            return SessionProjectSectionView(id: agent.agentId, agent: agent, projects: projects)
        }
        let known = Set(agents.map(\.agentId))
        let remaining = workspaces.filter { !known.contains($0.instanceId) }
        if !remaining.isEmpty {
            sections.append(
                SessionProjectSectionView(
                    id: projectsOtherSectionId,
                    agent: nil,
                    projects: remaining
                )
            )
        }
        return sections
    }

    static func recentWorkspaces(
        workspaces: [WorkspaceSummaryView],
        agents: [SessionListAgentSummary]
    ) -> [RecentWorkspacesView] {
        var agentIds = agents.map(\.agentId)
        for workspace in workspaces
        where !workspace.instanceId.isEmpty && !agentIds.contains(workspace.instanceId) {
            agentIds.append(workspace.instanceId)
        }
        var variants = [
            RecentWorkspacesView(
                agentId: nil,
                workspaces: ordered(workspaces, prioritizing: nil)
            )
        ]
        for agentId in agentIds {
            variants.append(
                RecentWorkspacesView(
                    agentId: agentId,
                    workspaces: ordered(workspaces, prioritizing: agentId)
                )
            )
        }
        return variants
    }

    private static func ordered(
        _ workspaces: [WorkspaceSummaryView],
        prioritizing agentId: String?
    ) -> [WorkspaceSummaryView] {
        var ordered = workspaces
        if let agentId {
            let preferred = workspaces.filter { $0.instanceId == agentId }
            let rest = workspaces.filter { $0.instanceId != agentId }
            ordered = preferred + rest
        }
        var seen = Set<String>()
        var result: [WorkspaceSummaryView] = []
        for workspace in ordered where seen.insert(workspace.cwd).inserted {
            result.append(workspace)
            if result.count == recentWorkspaceLimit { break }
        }
        return result
    }

    static func connectionPresentation(
        host: HostRow?,
        displayState: SessionListDisplayState,
        error: AppError?,
        showingCached: Bool,
        agents: [SessionListAgentSummary]
    ) -> SessionConnectionPresentation {
        guard let host else { return .connecting }
        let hasHostSnapshot = host.connection != .neverOpened || host.connectionCode != nil
        let rawStatus: HostConnectionStatus
        if hasHostSnapshot {
            rawStatus = HostConnectionStatus(connection: host.connection, code: host.connectionCode)
        } else {
            rawStatus = host.online ? .connected : .offline
        }
        let inventoryLoaded = !showingCached
            && (displayState == .content || displayState == .empty)
        let hasFailed = displayState == .failed || error != nil
        let awaitingInitialSync: Bool = {
            guard rawStatus.isOnline, !hasFailed else { return false }
            if !hasHostSnapshot && !inventoryLoaded { return true }
            return showingCached
        }()
        if awaitingInitialSync { return .connecting }
        let inventory = inventoryLoaded ? agents : nil
        switch rawStatus {
        case .connected, .degraded:
            let degraded = rawStatus == .degraded
            guard let inventory else {
                return degraded
                    ? .degraded(agentCount: nil)
                    : .healthy(agentCount: nil)
            }
            let online = UInt32(inventory.filter(\.isOnline).count)
            if !inventory.isEmpty, online == 0 {
                let name = inventory.count == 1 ? inventory.first?.name : nil
                return .agentOffline(name: name)
            }
            return degraded
                ? .degraded(agentCount: online)
                : .healthy(agentCount: online)
        case .unknown, .connecting:
            return .connecting
        case .reconnecting:
            return .reconnecting
        case .offline, .disconnected:
            return .hostOffline(cached: showingCached)
        case .unavailable(let code):
            return .terminal(code: code)
        }
    }
}
