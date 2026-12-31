// Workbench header and Cloud feedback banner for the session list.
//
// Renders the compact Scheme A Workspace Rail (smart Top-5 project pills +
// fixed directory anchor) plus an Agents attention pill only when an Agent
// needs attention.

import SwiftUI
import WhaleReinMobile

/// Lightweight scrollable first-row list header: optional Agents attention pill,
/// active Agent filter badge (only when a specific Agent is filtered), and the
/// Scheme A Workspace Rail. Rendered as a real list row (not an empty-section
/// header) so pull-to-refresh never settles behind the navigation bar and
/// scrolling gives the full screen back to session cards.
struct SessionListHeaderSection: View {
    let hasHost: Bool
    let hostName: String?
    let agents: [SessionListAgentSummary]
    let agentChips: [SessionAgentChipView]
    let workspaces: [WorkspaceSummaryView]
    let selectedCwd: String?
    let pinnedCwds: Set<String>
    let showsWorkspaceRail: Bool
    let onClearAgent: () -> Void
    let onSelectCwd: (String?) -> Void
    let onOpenDirectory: () -> Void
    @State private var showsAgentsSheet = false

    @ViewBuilder
    var body: some View {
        if hasHost && (showsAgentsAttention || showsWorkspaceRail || activeAgentChip != nil) {
            Section {
                VStack(alignment: .leading, spacing: 8) {
                    if showsAgentsAttention {
                        HStack {
                            SessionAgentsSummaryPill(agents: agents) {
                                showsAgentsSheet = true
                            }
                            Spacer(minLength: 0)
                        }
                        .sheet(isPresented: $showsAgentsSheet) {
                            HostAgentsSheetView(hostName: hostName, agents: agents)
                        }
                    }
                    if showsWorkspaceRail || activeAgentChip != nil {
                        HStack(spacing: 6) {
                            if let chip = activeAgentChip {
                                activeAgentPill(chip)
                            }
                            if showsWorkspaceRail {
                                SessionWorkspaceRailView(
                                    workspaces: workspaces,
                                    selectedCwd: selectedCwd,
                                    pinnedCwds: pinnedCwds,
                                    onSelectCwd: onSelectCwd,
                                    onOpenDirectory: onOpenDirectory
                                )
                            }
                        }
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

    private var activeAgentChip: SessionAgentChipView? {
        agentChips.first { $0.isSelected && !$0.isAll }
    }

    private func activeAgentPill(_ chip: SessionAgentChipView) -> some View {
        Button(action: onClearAgent) {
            HStack(spacing: 4) {
                Text(verbatim: chip.title ?? "")
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Image(systemName: "xmark")
                    .font(.caption2.weight(.bold))
                    .opacity(0.75)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .foregroundStyle(Color.accentColor)
            .background(Color.accentColor.opacity(0.14), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("sessions.agentChips")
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
