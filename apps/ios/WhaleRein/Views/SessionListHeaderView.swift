// Workbench header and Cloud feedback banner for the session list.
//
// Renders an optional top Scope bar (Multi-Agent dropdown switcher + Agents
// attention pill when an Agent needs attention) above a full-width Scheme A
// Workspace Rail (smart Top-N project pills + fixed directory anchor).

import SwiftUI
import WhaleReinMobile

/// Lightweight scrollable first-row list header: optional Scope row (Multi-Agent
/// dropdown switcher and/or Agents attention pill) stacked above the full-width
/// Scheme A Workspace Rail. Rendered as a real list row (not an empty-section
/// header) so pull-to-refresh never settles behind the navigation bar and
/// scrolling gives the full screen back to session cards.
struct SessionListHeaderSection: View {
    let hasHost: Bool
    let hostName: String?
    let agents: [SessionListAgentSummary]
    let agentChips: [SessionAgentChipView]
    let showsAgentSwitcher: Bool
    let workspaces: [WorkspaceSummaryView]
    let selectedCwd: String?
    let pinnedCwds: Set<String>
    var needsConfirmationCwds: Set<String> = []
    let showsWorkspaceRail: Bool
    let onOpenAgentsSheet: () -> Void
    let onSelectAgent: (SessionAgentChipView) -> Void
    let onSelectCwd: (String?) -> Void
    let onOpenDirectory: () -> Void

    @ViewBuilder
    var body: some View {
        if hasHost && (showsScopeRow || showsWorkspaceRail) {
            Section {
                VStack(alignment: .leading, spacing: 8) {
                    if showsScopeRow {
                        scopeRow
                    }
                    if showsWorkspaceRail {
                        SessionWorkspaceRailView(
                            workspaces: workspaces,
                            selectedCwd: selectedCwd,
                            pinnedCwds: pinnedCwds,
                            needsConfirmationCwds: needsConfirmationCwds,
                            onSelectCwd: onSelectCwd,
                            onOpenDirectory: onOpenDirectory
                        )
                    }
                }
                .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 2, trailing: 0))
                .listRowBackground(Color.clear)
                .listRowSeparator(.hidden)
            }
        }
    }

    private var showsAgentsAttention: Bool {
        SessionAgentsSummaryPill.shouldShow(for: agents)
    }

    private var showsScopeRow: Bool {
        showsAgentSwitcher || showsAgentsAttention
    }

    private var activeAgentChip: SessionAgentChipView? {
        agentChips.first { $0.isSelected && !$0.isAll }
    }

    private var hasHiddenAgentAttention: Bool {
        activeAgentChip != nil && agentChips.contains { $0.needsAttention && !$0.isSelected }
    }

    private var scopeRow: some View {
        HStack(spacing: 8) {
            if showsAgentSwitcher {
                agentSwitcherMenu
                Spacer(minLength: 0)
                if showsAgentsAttention {
                    SessionAgentsSummaryPill(agents: agents, onTap: onOpenAgentsSheet)
                        .fixedSize(horizontal: true, vertical: false)
                }
            } else if showsAgentsAttention {
                SessionAgentsSummaryPill(agents: agents, onTap: onOpenAgentsSheet)
                Spacer(minLength: 0)
            }
        }
    }

    private var agentSwitcherMenu: some View {
        let active = activeAgentChip
        return Menu {
            ForEach(agentChips, id: \.id) { chip in
                Button {
                    onSelectAgent(chip)
                } label: {
                    Text(verbatim: chip.title ?? L10nKey.sessionsFilterAll.string)
                    if chip.isSelected {
                        Image(systemName: "checkmark")
                    } else if chip.needsAttention {
                        Image(systemName: "exclamationmark.circle.fill")
                    }
                }
                .accessibilityIdentifier("sessions.agentChip.\(chip.id)")
            }
        } label: {
            HStack(spacing: 5) {
                if let active {
                    Circle()
                        .fill(active.isOnline ? Color.green : Color(.tertiaryLabel))
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                    Text(verbatim: active.title ?? "")
                        .font(.footnote.weight(.semibold))
                        .lineLimit(1)
                        .truncationMode(.tail)
                } else {
                    Image(systemName: "cpu")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    Text(L10nKey.sessionsAgentsTitle.key)
                        .font(.footnote.weight(.medium))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Text(verbatim: "·")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                    Text(L10nKey.sessionsFilterAll.key)
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                }
                if hasHiddenAgentAttention {
                    Circle()
                        .fill(Color.orange)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                }
                Image(systemName: "chevron.up.chevron.down")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(active != nil ? Color.accentColor.opacity(0.8) : Color.secondary)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .foregroundStyle(active != nil ? Color.accentColor : Color.primary)
            .background(
                active != nil
                    ? Color.accentColor.opacity(0.14)
                    : Color(.secondarySystemGroupedBackground),
                in: Capsule()
            )
            .overlay {
                if active == nil {
                    Capsule()
                        .strokeBorder(Color(.separator).opacity(0.45), lineWidth: 0.5)
                }
            }
            .contentShape(Capsule())
        }
        .accessibilityLabel(Text(L10nKey.sessionsAgentsTitle.key))
        .accessibilityValue(Text(verbatim: agentSwitcherAccessibilityValue))
        .accessibilityIdentifier("sessions.agentChips")
    }

    private var agentSwitcherAccessibilityValue: String {
        let current = activeAgentChip?.title ?? L10nKey.sessionsFilterAll.string
        if hasHiddenAgentAttention {
            return "\(current), \(L10nKey.sessionsNeedsConfirmation.string)"
        }
        return current
    }
}

/// Compact Agents status summary pill shown only when at least one Agent needs
/// attention (offline, unavailable, or all Agents disabled).
struct SessionAgentsSummaryPill: View {
    let agents: [SessionListAgentSummary]
    let onTap: () -> Void

    static func shouldShow(for agents: [SessionListAgentSummary]) -> Bool {
        guard !agents.isEmpty else { return false }
        let enabled = agents.filter { $0.availability != .disabled }
        if enabled.isEmpty { return true }
        return enabled.contains { !$0.isOnline || $0.availability == .unavailable }
    }

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 5) {
                Circle()
                    .fill(dotColor)
                    .frame(width: 6, height: 6)
                    .accessibilityHidden(true)
                Text(verbatim: label)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Image(systemName: "chevron.right")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(Color(.secondarySystemFill), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("sessions.agentsPill")
    }

    private var enabledAgents: [SessionListAgentSummary] {
        agents.filter { $0.availability != .disabled }
    }

    private var onlineCount: Int {
        enabledAgents.filter(\.isOnline).count
    }

    private var hasUnavailable: Bool {
        enabledAgents.contains { $0.availability == .unavailable }
    }

    private var dotColor: Color {
        if hasUnavailable { return .orange }
        if !enabledAgents.isEmpty && onlineCount == enabledAgents.count { return .green }
        if onlineCount > 0 { return .orange }
        return Color(.tertiaryLabel)
    }

    var label: String {
        if onlineCount == enabledAgents.count {
            return String.localizedStringWithFormat(
                NSLocalizedString(L10nKey.sessionsAgentsPillCount.rawValue, comment: ""),
                Int64(enabledAgents.count)
            )
        }
        return String.localizedStringWithFormat(
            NSLocalizedString(L10nKey.sessionsAgentsPillReady.rawValue, comment: ""),
            Int64(onlineCount),
            Int64(enabledAgents.count)
        )
    }
}

/// Cloud-only feedback for a host switch started from the switcher menu.
struct SessionListCloudFeedbackSection: View {
    let feedback: CloudHostSwitcherPresentation.Feedback?
    let onManageDevices: () -> Void

    @ViewBuilder
    var body: some View {
        if let feedback {
            Section {
                VStack(alignment: .leading, spacing: 10) {
                    Label(feedback.errorKey.key, systemImage: "exclamationmark.triangle.fill")
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("sessions.cloudError")
                    if feedback.offersManageDevices {
                        Button(L10n.cloudManageDevices.key) {
                            onManageDevices()
                        }
                        .font(.footnote.weight(.medium))
                        .accessibilityIdentifier("sessions.cloudError.manageDevices")
                    }
                }
            }
        }
    }
}
