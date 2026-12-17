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

/// Section composition for the workbench list.
enum SessionListSections {
    /// Grouped sections shown alongside the pinned active section. Recent mode
    /// removes pinned IDs from its rows; Projects mode must remove them from
    /// the Agent/folder groups for the same one-row-per-session invariant.
    static func grouped(
        _ sections: [AgentSessionSection],
        pinnedSessionIds: Set<String>
    ) -> [AgentSessionSection] {
        guard !pinnedSessionIds.isEmpty else { return sections }
        return sections.compactMap { section in
            let folders = section.folders.compactMap { folder -> SessionFolderGroup? in
                let sessions = folder.sessions.filter { !pinnedSessionIds.contains($0.sessionId) }
                guard !sessions.isEmpty else { return nil }
                return SessionFolderGroup(
                    id: folder.id,
                    name: folder.name,
                    path: folder.path,
                    sessions: sessions
                )
            }
            guard !folders.isEmpty else { return nil }
            return AgentSessionSection(
                id: section.id,
                agentId: section.agentId,
                name: section.name,
                isOnline: section.isOnline,
                folders: folders
            )
        }
    }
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
        // Core owns workspace keys, display names, ordering and path
        // normalization (including Windows separators). Re-grouping by raw
        // `cwd` here would silently undo that policy in the iOS switcher.
        let byId = Dictionary(uniqueKeysWithValues: rows.map { ($0.sessionId, $0) })
        var result: [SessionFolderGroup] = []
        for group in workspaceGroups {
            let sessions = group.sessionIds.compactMap { byId[$0] }
            guard !sessions.isEmpty else { continue }
            result.append(SessionFolderGroup(
                id: group.id,
                name: group.name,
                path: group.path,
                sessions: sessions
            ))
        }
        // Defensive fallback for a row the current snapshot does not group yet.
        let covered = Set(result.flatMap { $0.sessions.map(\.sessionId) })
        let leftover = rows.filter { !covered.contains($0.sessionId) }
        if !leftover.isEmpty {
            result.append(SessionFolderGroup(
                id: "workspace.other",
                name: L10n.sessionsWorkspaceOther.string,
                path: nil,
                sessions: leftover.sorted { $0.updatedAtUnixMs > $1.updatedAtUnixMs }
            ))
        }
        return result
    }
}

extension SessionRow {
    var folderPath: String { cwd }
}

extension AppStateBridge {
    /// Most-recently active folders used by the create sheet and direct-create
    /// affordance. Paths are deduplicated and preserve Core's row order.
    var recentSessionFolders: [SessionFolderGroup] {
        let byId = Dictionary(uniqueKeysWithValues: visibleSessions.map { ($0.sessionId, $0) })
        var result: [SessionFolderGroup] = []
        for group in workspaceGroups where group.path != nil {
            guard let row = group.sessionIds.compactMap({ byId[$0] }).first else { continue }
            result.append(SessionFolderGroup(
                id: group.id,
                name: group.name,
                path: group.path,
                sessions: [row]
            ))
            if result.count == 8 { break }
        }
        return result
    }
}
