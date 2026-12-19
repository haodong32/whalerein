// Agent picker rows for the create sheet. The selector is hidden when the Host
// has exactly one, online Agent; offline Agents stay visible but disabled.

import SwiftUI
import WhaleReinMobile

extension SessionCreateView {
    var agentOptions: [AgentOption] {
        guard let bridge else { return [] }
        let managed = bridge.agents(for: hostId)
        if !managed.isEmpty {
            return managed.map {
                AgentOption(id: $0.agentId, name: $0.name, isOnline: $0.availability == "online")
            }
        }
        guard bridge.sessionHostId == hostId else { return [] }
        return bridge.sessionAgents.map {
            AgentOption(id: $0.agentId, name: $0.name, isOnline: $0.isOnline)
        }
    }

    var effectiveAgentId: String? {
        Self.resolveAgentId(
            selected: agentId,
            initial: nil,
            onlineAgentIds: agentOptions.filter(\.isOnline).map(\.id)
        )
    }

    /// Hidden only when the Host exposes exactly one, online Agent.
    var showsAgentSection: Bool {
        !(agentOptions.count == 1 && agentOptions.first?.isOnline == true)
    }

    var agentSubtitle: String? {
        guard agentOptions.count == 1, let agent = agentOptions.first, agent.isOnline else {
            return nil
        }
        if let host = bridge?.host(hostId)?.displayName, !host.isEmpty {
            return "\(host) · \(agent.name)"
        }
        return agent.name
    }

    @ViewBuilder
    var agentSection: some View {
        Section {
            if agentOptions.isEmpty {
                Text(L10nKey.sessionsAgentOffline.key)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(agentOptions) { option in
                    agentRow(option)
                }
            }
        } header: {
            Text(L10nKey.sessionsCreateAgent.key)
        }
    }

    private func agentRow(_ option: AgentOption) -> some View {
        Button {
            agentId = option.id
        } label: {
            HStack(spacing: 10) {
                Circle()
                    .fill(option.isOnline ? Color.green : Color(.tertiaryLabel))
                    .frame(width: 8, height: 8)
                    .accessibilityHidden(true)
                Text(verbatim: option.name)
                    .foregroundStyle(option.isOnline ? .primary : .secondary)
                Spacer(minLength: 8)
                if option.id == effectiveAgentId {
                    Image(systemName: "checkmark")
                        .foregroundStyle(.tint)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!option.isOnline)
        .accessibilityIdentifier("create.agent.\(option.id)")
    }
}
