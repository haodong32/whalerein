// Create-sheet decisions kept out of `SessionCreateView.swift`: which Agents
// and folders are offered, how the sheet seeds and validates its selection, and
// the submit sequencing around Core's create projection. Views render the
// results and apply the outcome; no business rule is re-derived here — the
// Agent/folder memory and the create confirmation both come from Core.

import Foundation
import WhaleReinMobile

/// Folder choice for the create sheet: one of Core's recent workspaces, the
/// Agent default, or an explicit path.
enum SessionCreateDirectoryChoice: Equatable {
    case recent(String)
    case agentDefault
    case custom(String)
}

/// Which directory affordance the create sheet offers for its Host.
enum SessionCreateDirectoryBrowseMode: Equatable {
    /// The remote Host browser, available only while the Host is live.
    case remoteBrowser
    /// The plain custom-path sheet fallback for an offline/unknown Host.
    case customPath
}

/// One selectable Agent in the create sheet.
struct SessionCreateAgentOption: Identifiable, Equatable {
    let id: String
    let name: String
    let isOnline: Bool
    let subtitle: String?

    init(id: String, name: String, isOnline: Bool, subtitle: String? = nil) {
        self.id = id
        self.name = name
        self.isOnline = isOnline
        self.subtitle = subtitle
    }
}

/// Outcome of one submitted create. The view maps it to navigation, a retained
/// notice, an inline error or nothing.
enum SessionCreateOutcome: Equatable {
    case confirmed(sessionId: String)
    case retained(sessionId: String)
    case failure(L10nKey)
    case cancelled
}

@MainActor
enum SessionCreatePresentation {
    // MARK: - Agents

    /// Managed Agents for the Host when Core projects them, otherwise the
    /// selected Host's session Agents.
    static func agentOptions(
        bridge: AppStateBridge?,
        hostId: String
    ) -> [SessionCreateAgentOption] {
        guard let bridge else { return [] }
        let managed = bridge.agents(for: hostId)
        if !managed.isEmpty {
            return disambiguatedAgentOptions(
                managed.map { ($0.agentId, $0.name, $0.availability == "online", $0.profile) }
            )
        }
        guard bridge.sessionHostId == hostId else { return [] }
        return disambiguatedAgentOptions(
            bridge.sessionAgents.map { ($0.agentId, $0.name, $0.isOnline, $0.origin ?? "") }
        )
    }

    private struct AgentSubtitleKey: Hashable {
        let name: String
        let detail: String
    }

    private static func disambiguatedAgentOptions(
        _ entries: [(id: String, name: String, isOnline: Bool, detail: String)]
    ) -> [SessionCreateAgentOption] {
        var nameCounts: [String: Int] = [:]
        var detailCounts: [AgentSubtitleKey: Int] = [:]
        for entry in entries {
            nameCounts[entry.name, default: 0] += 1
            let trimmed = entry.detail.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                detailCounts[AgentSubtitleKey(name: entry.name, detail: trimmed), default: 0] += 1
            }
        }
        return entries.map { entry in
            let subtitle: String?
            if nameCounts[entry.name, default: 0] > 1 {
                let trimmed = entry.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty,
                   detailCounts[AgentSubtitleKey(name: entry.name, detail: trimmed), default: 0] == 1 {
                    subtitle = trimmed
                } else {
                    subtitle = entry.id
                }
            } else {
                subtitle = nil
            }
            return SessionCreateAgentOption(
                id: entry.id,
                name: entry.name,
                isOnline: entry.isOnline,
                subtitle: subtitle
            )
        }
    }

    static func onlineAgentIds(bridge: AppStateBridge?, hostId: String) -> [String] {
        guard let bridge else { return [] }
        let managed = bridge.agents(for: hostId)
        if !managed.isEmpty {
            return managed.filter { $0.availability == "online" }.map(\.agentId)
        }
        guard bridge.sessionHostId == hostId else { return [] }
        return bridge.sessionAgents.filter(\.isOnline).map(\.agentId)
    }

    static func resolveAgentId(
        selected: String?,
        initial: String?,
        onlineAgentIds: [String]
    ) -> String? {
        if let selected, onlineAgentIds.contains(selected) {
            return selected
        }
        if let initial, onlineAgentIds.contains(initial) {
            return initial
        }
        return onlineAgentIds.count == 1 ? onlineAgentIds[0] : nil
    }

    static func effectiveAgentId(
        selected: String?,
        options: [SessionCreateAgentOption]
    ) -> String? {
        resolveAgentId(
            selected: selected,
            initial: nil,
            onlineAgentIds: options.filter(\.isOnline).map(\.id)
        )
    }

    /// Hidden only when the Host exposes exactly one, online Agent.
    static func showsAgentSection(_ options: [SessionCreateAgentOption]) -> Bool {
        !(options.count == 1 && options.first?.isOnline == true)
    }

    static func agentSubtitle(
        options: [SessionCreateAgentOption],
        hostName: String?
    ) -> String? {
        guard options.count == 1, let agent = options.first, agent.isOnline else {
            return nil
        }
        if let hostName, !hostName.isEmpty {
            return "\(hostName) · \(agent.name)"
        }
        return agent.name
    }

    // MARK: - Directories

    /// Browse mode for one already-projected Host connection status. A remote
    /// Host browser needs a live Host; every non-online status keeps the plain
    /// custom-path sheet fallback.
    static func directoryBrowseMode(status: HostConnectionStatus) -> SessionCreateDirectoryBrowseMode {
        status.isOnline ? .remoteBrowser : .customPath
    }

    /// Browse mode for the create sheet's Host. Uses the same authoritative
    /// `hostStatus(for:fallbackOnline:)` projection as the session list and
    /// Settings: a Host connection snapshot (including offline/error) wins over
    /// the stale summary `online` flag; the list/Cloud flag is only the
    /// pre-snapshot fallback.
    static func directoryBrowseMode(
        bridge: AppStateBridge?,
        hostId: String
    ) -> SessionCreateDirectoryBrowseMode {
        guard let bridge else { return .customPath }
        let fallbackOnline = bridge.host(hostId)?.online == true
        return directoryBrowseMode(
            status: bridge.hostStatus(for: hostId, fallbackOnline: fallbackOnline)
        )
    }

    /// Seed the create sheet's directory choice.
    ///
    /// An explicit folder context (a project drill-down) still wins; otherwise
    /// a remembered "Use Agent default" choice selects the Agent default row,
    /// then the remembered/suggested folder, then the recent-workspace list.
    /// This is a UI-only preference order over Core's projection.
    static func resolveDirectory(
        initialCwd: String?,
        rememberedCwd: String?,
        rememberedAgentDefault: Bool,
        recentCwds: [String]
    ) -> SessionCreateDirectoryChoice {
        if let initialCwd, !initialCwd.isEmpty {
            return recentCwds.contains(initialCwd) ? .recent(initialCwd) : .custom(initialCwd)
        }
        if rememberedAgentDefault {
            return .agentDefault
        }
        if let rememberedCwd, !rememberedCwd.isEmpty {
            return recentCwds.contains(rememberedCwd) ? .recent(rememberedCwd) : .custom(rememberedCwd)
        }
        return .agentDefault
    }

    /// Initial draft for the custom-path field: the current custom path, else
    /// Core's suggested folder for the Host.
    static func customPathSeed(
        directory: SessionCreateDirectoryChoice,
        suggestedCwd: String?
    ) -> String {
        if case let .custom(path) = directory {
            return path
        }
        return suggestedCwd ?? "/"
    }

    /// Trimmed custom path, or `nil` when the field is empty.
    static func appliedCustomPath(_ draft: String) -> String? {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    /// Normalize a browsed or entered path for display via Core's shared
    /// cross-platform path rule (trims whitespace and trailing separators while
    /// preserving POSIX and Windows roots).
    static func normalizedDisplayPath(_ raw: String) -> String {
        WhaleReinMobile.normalizeRemotePath(raw: raw)
    }

    /// Primary row title for a custom folder path, delegated to Core so the
    /// iOS shell never parses Host paths locally.
    static func folderDisplayName(for normalizedPath: String) -> String {
        WhaleReinMobile.remotePathDisplayName(raw: normalizedPath)
    }

    /// Maps a browsed or manually entered path to `.recent` if it matches an
    /// existing recent workspace, or `.custom` otherwise, after normalizing
    /// trailing slashes.
    static func directoryChoice(
        forPath raw: String,
        recentWorkspaces: [WorkspaceSummaryView]
    ) -> SessionCreateDirectoryChoice {
        let normalized = normalizedDisplayPath(raw)
        if let matched = recentWorkspaces.first(where: { normalizedDisplayPath($0.cwd) == normalized }) {
            return .recent(matched.cwd)
        }
        return .custom(normalized)
    }

    // MARK: - Submission

    static func canSubmit(
        isSubmitting: Bool,
        bridge: AppStateBridge?,
        hostId: String,
        effectiveAgentId: String?,
        directory: SessionCreateDirectoryChoice
    ) -> Bool {
        guard !isSubmitting,
              bridge?.canCreateSession(hostId: hostId) == true,
              effectiveAgentId != nil
        else { return false }
        switch directory {
        case .recent(let path), .custom(let path):
            return !path.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        case .agentDefault:
            return true
        }
    }

    /// Core's create request for the current sheet selection.
    static func request(
        agentId: String,
        directory: SessionCreateDirectoryChoice
    ) -> SessionCreateRequest {
        let cwd: String?
        switch directory {
        case .recent(let path):
            cwd = path
        case .agentDefault:
            cwd = nil
        case .custom(let path):
            cwd = path.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return SessionCreateRequest(
            cwd: cwd,
            workspaceId: nil,
            agentPreset: nil,
            preferredSessionId: nil,
            instanceId: agentId
        )
    }

    /// Load or re-read the Host's create support unless the projection already
    /// confirms this Host can create.
    ///
    /// `createSupportKnown` alone cannot gate this read: Core marks a failed
    /// probe as known (`fail_create_agents`) and an empty Agent list is also a
    /// known answer that can become available later. Every other state leaves
    /// create unavailable, so the list refresh / create sheet re-issues the
    /// same `LoadSessionCreateAgents` read Core already supports to recover it.
    static func loadCreateSupport(bridge: AppStateBridge, hostId: String) async {
        guard !bridge.canCreateSession(hostId: hostId) else { return }
        await bridge.loadCreateSupport(hostId: hostId)
    }

    /// Agent to seed after create support loads: the current selection, else the
    /// remembered/only online Agent.
    static func seededAgentId(
        current: String?,
        bridge: AppStateBridge?,
        hostId: String
    ) -> String? {
        if let current { return current }
        return resolveAgentId(
            selected: nil,
            initial: nil,
            onlineAgentIds: onlineAgentIds(bridge: bridge, hostId: hostId)
        )
    }
}

/// One create submission: dispatch Core's create, then report whether the
/// confirmation still belongs to the identity/activation that started it.
@MainActor
struct SessionCreateSubmission {
    let bridge: AppStateBridge?
    let hostId: String
    let lifecycle: SessionCreateLifecycle?
    let lifecycleIsCurrent: ((SessionCreateLifecycle) -> Bool)?
    #if DEBUG
    var createOverride: ((String, SessionCreateRequest) async -> String?)?
    #endif

    func submit(
        agentId: String,
        directory: SessionCreateDirectoryChoice,
        token: SessionCreateSubmissionToken
    ) async -> SessionCreateOutcome {
        let startedLifecycle = lifecycle
        let request = SessionCreatePresentation.request(agentId: agentId, directory: directory)
        guard let sessionId = await performCreate(request: request) else {
            guard completionIsCurrent(startedLifecycle), !token.isCancelled else {
                return .cancelled
            }
            let key = bridge?.lastErrorCode
                .map { L10nKey.errorKey(for: $0) } ?? .errorInternal
            return .failure(key)
        }
        // A confirmation that arrives after the runtime replacement or identity
        // transition must not reopen a conversation or surface a stale notice.
        guard completionIsCurrent(startedLifecycle) else { return .cancelled }
        guard !token.isCancelled else { return .retained(sessionId: sessionId) }
        return .confirmed(sessionId: sessionId)
    }

    private func completionIsCurrent(_ started: SessionCreateLifecycle?) -> Bool {
        guard let started else { return true }
        guard let lifecycleIsCurrent else { return false }
        return lifecycleIsCurrent(started)
    }

    private func performCreate(request: SessionCreateRequest) async -> String? {
        #if DEBUG
        if let createOverride {
            return await createOverride(hostId, request)
        }
        #endif
        return await bridge?.createSession(hostId: hostId, request: request)
    }
}
