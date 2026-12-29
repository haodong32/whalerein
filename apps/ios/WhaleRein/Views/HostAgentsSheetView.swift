// Per-Host Agents status sheet rendered from Core's `SessionListAgentSummary`
// projection. Keeps Hub connectivity (green dot in the header) separate from
// each Agent's Online / Offline / Unavailable / Disabled state.

import SwiftUI
import WhaleReinMobile

struct HostAgentsSheetView: View {
    let hostName: String?
    let agents: [SessionListAgentSummary]
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(agents) { agent in
                        HostAgentStatusRow(agent: agent)
                    }
                } header: {
                    if let hostName, !hostName.isEmpty {
                        Text(verbatim: hostName)
                    }
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle(L10nKey.sessionsAgentsTitle.key)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) {
                        dismiss()
                    }
                    .accessibilityIdentifier("hostAgents.done")
                }
            }
        }
        .presentationDetents([.medium, .large])
        .accessibilityIdentifier("hostAgents.sheet")
    }
}

private struct HostAgentStatusRow: View {
    let agent: SessionListAgentSummary

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: agent.name)
                        .font(.body.weight(.medium))
                        .foregroundStyle(isDisabled ? .secondary : .primary)
                        .lineLimit(1)
                    if let origin = agent.origin, !origin.isEmpty {
                        Text(verbatim: origin.uppercased())
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                HStack(spacing: 5) {
                    Circle()
                        .fill(statusColor)
                        .frame(width: 7, height: 7)
                        .accessibilityHidden(true)
                    Text(statusKey.key)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(statusTextColor)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(statusColor.opacity(0.12), in: Capsule())
            }
            if let hintKey {
                Text(hintKey.key)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("hostAgents.row.\(agent.agentId)")
    }

    private var isDisabled: Bool {
        agent.availability == .disabled
    }

    private var statusKey: L10nKey {
        switch agent.availability {
        case .online, .stale:
            return .sessionsAgentOnline
        case .unavailable:
            return .sessionsAgentUnavailable
        case .disabled:
            return .sessionsAgentDisabled
        case .offline, .unspecified:
            return .sessionsAgentOffline
        }
    }

    private var statusColor: Color {
        switch agent.availability {
        case .online, .stale:
            return .green
        case .unavailable:
            return .orange
        case .disabled, .offline, .unspecified:
            return Color(.tertiaryLabel)
        }
    }

    private var statusTextColor: Color {
        switch agent.availability {
        case .online, .stale:
            return .green
        case .unavailable:
            return .orange
        case .disabled, .offline, .unspecified:
            return .secondary
        }
    }

    private var hintKey: L10nKey? {
        switch agent.availability {
        case .online, .stale:
            return nil
        case .unavailable:
            return .sessionsAgentsHintUnavailable
        case .disabled:
            return .sessionsAgentsHintDisabled
        case .offline, .unspecified:
            return .sessionsAgentsHintOffline
        }
    }
}
