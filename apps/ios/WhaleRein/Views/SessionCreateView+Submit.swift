// Submission and Agent resolution for the create sheet. The created row is
// located through Core's session list; the shell never builds a synthetic row.

import SwiftUI
import WhaleReinMobile

extension SessionCreateView {
    var canSubmit: Bool {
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

    func loadSupportIfNeeded() async {
        guard let bridge, !bridge.createSupportKnown(hostId: hostId) else { return }
        await bridge.loadCreateSupport(hostId: hostId)
        if agentId == nil {
            agentId = Self.resolveAgentId(
                selected: nil,
                initial: nil,
                onlineAgentIds: agentOptions.filter(\.isOnline).map(\.id)
            )
        }
    }

    func submit() async {
        guard let bridge, let agentId = effectiveAgentId, canSubmit else { return }
        isSubmitting = true
        errorKey = nil
        defer { isSubmitting = false }
        let cwd: String?
        switch directory {
        case .recent(let path):
            cwd = path
        case .agentDefault:
            cwd = nil
        case .custom(let path):
            cwd = path.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let request = SessionCreateRequest(
            cwd: cwd,
            workspaceId: nil,
            agentPreset: nil,
            preferredSessionId: nil,
            instanceId: agentId
        )
        guard let sessionId = await bridge.createSession(hostId: hostId, request: request) else {
            errorKey = bridge.lastErrorCode
                .map { L10nKey.errorKey(for: AppStateBridge.appErrorCode($0)) } ?? .errorInternal
            return
        }
        SessionCreateMemory.save(hostId: hostId, agentId: agentId, cwd: cwd)
        guard let row = await bridge.createdSessionRow(hostId: hostId, sessionId: sessionId) else {
            errorKey = .errorInternal
            return
        }
        openConversation(row)
        dismiss()
    }

    static func onlineAgentIds(bridge: AppStateBridge?, hostId: String) -> [String] {
        guard let bridge else { return [] }
        let managed = bridge.agents(for: hostId)
        if !managed.isEmpty {
            return managed.filter { $0.availability == "online" }.map(\.agentId)
        }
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
}
