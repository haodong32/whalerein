// Submission and Agent resolution for the create sheet. A confirmed create is
// opened by identity so Core can resolve the inventory row even when the
// switcher's search, workspace or Agent filter hides it; the shell never builds
// a synthetic row.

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
        let token = submission
        let startedLifecycle = lifecycle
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
        guard let sessionId = await performCreate(hostId: hostId, request: request) else {
            guard completionIsCurrent(startedLifecycle), !token.isCancelled else { return }
            errorKey = bridge.lastErrorCode
                .map { L10nKey.errorKey(for: AppStateBridge.appErrorCode($0)) } ?? .errorInternal
            return
        }
        // A confirmation that arrives after the runtime replacement or identity
        // transition must not reopen a conversation or surface a stale notice.
        guard completionIsCurrent(startedLifecycle) else { return }
        guard !token.isCancelled else {
            onRetainedResult?(hostId, sessionId)
            return
        }
        // Core records the confirmed create's Agent and cwd as the instance's
        // create preference; the sheet never writes the memory itself.
        openConversation(hostId, sessionId)
        dismiss()
    }

    private func completionIsCurrent(_ started: SessionCreateLifecycle?) -> Bool {
        guard let started else { return true }
        guard let lifecycleIsCurrent else { return false }
        return lifecycleIsCurrent(started)
    }

    private func performCreate(
        hostId: String,
        request: SessionCreateRequest
    ) async -> String? {
        #if DEBUG
        if let createOverride {
            return await createOverride(hostId, request)
        }
        #endif
        return await bridge?.createSession(hostId: hostId, request: request)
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
}
