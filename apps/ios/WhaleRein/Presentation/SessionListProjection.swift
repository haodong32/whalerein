// Presentation-only grouping for the native session list. Core owns the rows,
// search, archive filtering and workspace grouping; this file only arranges the
// already-projected rows by Agent and folder for the two-level disclosure UI.

import Foundation
import WhaleReinMobile

struct SessionFolderGroup: Identifiable, Equatable {
    let id: String
    let name: String
    let path: String?
    let sessions: [SessionRow]
}

struct AgentSessionSection: Identifiable, Equatable {
    let id: String
    /// Canonical Agent ID for dispatch actions; `nil` for synthetic fallback sections.
    let agentId: String?
    let name: String
    let isOnline: Bool
    let folders: [SessionFolderGroup]
}

extension AppStateBridge {
    /// Agent-first sections with folder disclosure groups, online Agents first.
    var agentSessionSections: [AgentSessionSection] {
        let rows = visibleSessions
        let hostOnline = hosts
            .first(where: { $0.hostId == sessionHostId })
            .map { hostStatus(for: $0.hostId, fallbackOnline: $0.online).isOnline } ?? false
        let agents = sessionAgents
        var grouped: [String: [SessionRow]] = [:]
        for row in rows {
            grouped[row.agentId ?? "", default: []].append(row)
        }

        var sections: [AgentSessionSection] = agents.map { agent in
            AgentSessionSection(
                id: agent.agentId,
                agentId: agent.agentId,
                name: agent.name,
                isOnline: hostOnline && agent.availability == "online",
                folders: folders(for: grouped.removeValue(forKey: agent.agentId) ?? [])
            )
        }
        // Unknown or not-yet-loaded Agents still need a visible section.
        for (agentId, agentRows) in grouped {
            sections.append(AgentSessionSection(
                id: agentId.isEmpty ? "agent.unknown" : agentId,
                agentId: agentId.isEmpty ? nil : agentId,
                name: agentId.isEmpty ? "DSH" : agentId,
                isOnline: hostOnline,
                folders: folders(for: agentRows)
            ))
        }
        if sections.isEmpty, !rows.isEmpty {
            sections = [AgentSessionSection(
                id: "agent.known",
                agentId: nil,
                name: "DSH",
                isOnline: hostOnline,
                folders: folders(for: rows)
            )]
        }
        return sections.sorted {
            if $0.isOnline != $1.isOnline { return $0.isOnline }
            let left = $0.name.localizedCaseInsensitiveCompare($1.name)
            return left == .orderedSame ? $0.id < $1.id : left == .orderedAscending
        }
    }

    func rows(in folder: SessionFolderGroup) -> [SessionRow] {
        folder.sessions
    }

    private func folders(for rows: [SessionRow]) -> [SessionFolderGroup] {
        var grouped: [String: [SessionRow]] = [:]
        for row in rows {
            grouped[row.cwd, default: []].append(row)
        }
        return grouped.map { cwd, sessions in
            let sorted = sessions.sorted { $0.updatedAtUnixMs > $1.updatedAtUnixMs }
            return SessionFolderGroup(
                id: cwd.isEmpty ? "workspace.other" : cwd,
                name: cwd.isEmpty
                    ? L10n.sessionsWorkspaceOther.string
                    : URL(fileURLWithPath: cwd).lastPathComponent,
                path: cwd.isEmpty ? nil : cwd,
                sessions: sorted
            )
        }
        .sorted {
            let left = $0.sessions.first?.updatedAtUnixMs ?? 0
            let right = $1.sessions.first?.updatedAtUnixMs ?? 0
            return left > right
        }
    }
}

extension SessionRow {
    var folderPath: String { cwd }
}

extension AppStateBridge {
    /// Most-recently active folders used by the create sheet and direct-create
    /// affordance. Paths are deduplicated and preserve Core's row order.
    var recentSessionFolders: [SessionFolderGroup] {
        var seen = Set<String>()
        var result: [SessionFolderGroup] = []
        for row in visibleSessions where !row.cwd.isEmpty && seen.insert(row.cwd).inserted {
            result.append(SessionFolderGroup(
                id: row.cwd,
                name: URL(fileURLWithPath: row.cwd).lastPathComponent,
                path: row.cwd,
                sessions: [row]
            ))
        }
        return Array(result.prefix(8))
    }
}