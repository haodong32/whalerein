// Workbench header and Cloud feedback banner for the session list.
//
// Every value rendered here is a Core projection or a screen binding: the
// header never re-derives grouping, connection or filter state in Swift.

import SwiftUI
import WhaleReinMobile

/// The compact list header: Host connection status, optional Multi-Agent chips
/// and the Recent / Projects switch, collapsed into one inset-grouped section
/// header so those controls stay tight under the large navigation title.
struct SessionListHeaderSection: View {
    let hasHost: Bool
    let hostName: String?
    let hostPresentation: SessionConnectionPresentation
    let agents: [SessionListAgentSummary]
    let chips: [SessionAgentChipView]
    let showsAgentChips: Bool
    let showsModePicker: Bool
    let viewMode: Binding<SessionListView.ViewMode>
    let onSelectAgent: (SessionAgentChipView) -> Void
    @State private var showsAgentsSheet = false

    @ViewBuilder
    var body: some View {
        if hasHost {
            Section {
                EmptyView()
            } header: {
                VStack(alignment: .leading, spacing: 10) {
                    hostStatusStrip
                    if showsAgentChips {
                        SessionAgentChipsBar(chips: chips, onSelect: onSelectAgent)
                    }
                    if showsModePicker {
                        modePicker
                    }
                }
                .textCase(nil)
                .listRowInsets(EdgeInsets(top: 2, leading: 0, bottom: 6, trailing: 0))
            }
        }
    }

    /// Connection badge for the selected Hub plus a compact Agents status pill
    /// shown only when at least one Agent needs attention (offline, unavailable,
    /// or all Agents disabled).
    private var hostStatusStrip: some View {
        HStack(spacing: 8) {
            ConnectionStatusIndicator(presentation: hostPresentation, style: .full)
            Spacer(minLength: 0)
            if SessionAgentsSummaryPill.shouldShow(for: agents) {
                SessionAgentsSummaryPill(agents: agents) {
                    showsAgentsSheet = true
                }
            }
        }
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityIdentifier("sessions.hostStatus")
        .sheet(isPresented: $showsAgentsSheet) {
            HostAgentsSheetView(hostName: hostName, agents: agents)
        }
    }

    private var modePicker: some View {
        Picker("", selection: viewMode) {
            Text(L10n.sessionsModeRecent.key).tag(SessionListView.ViewMode.recent)
            Text(L10n.sessionsModeProjects.key).tag(SessionListView.ViewMode.projects)
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .accessibilityIdentifier("sessions.modePicker")
    }
}

/// Compact Agents status summary pill on the right of the Hub status strip.
struct SessionAgentsSummaryPill: View {
    let agents: [SessionListAgentSummary]
    let onTap: () -> Void

    /// Hidden when every enabled Agent is online so the status strip stays quiet;
    /// shown whenever any enabled Agent is offline or unavailable, or when all
    /// configured Agents are disabled.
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
        if hasUnavailable {
            return .orange
        }
        if !enabledAgents.isEmpty && onlineCount == enabledAgents.count {
            return .green
        }
        if onlineCount > 0 {
            return .orange
        }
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

/// Horizontally scrolling Multi-Agent filter chips projected by Core.
struct SessionAgentChipsBar: View {
    let chips: [SessionAgentChipView]
    let onSelect: (SessionAgentChipView) -> Void

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(chips, id: \.id) { chip in
                    SessionAgentChipButton(chip: chip, onSelect: onSelect)
                }
            }
            .padding(.vertical, 2)
        }
        .accessibilityIdentifier("sessions.agentChips")
    }
}

/// One Agent filter chip; selection and attention state come from Core.
private struct SessionAgentChipButton: View {
    let chip: SessionAgentChipView
    let onSelect: (SessionAgentChipView) -> Void

    var body: some View {
        Button {
            onSelect(chip)
        } label: {
            HStack(spacing: 6) {
                if !chip.isAll, !chip.isOnline {
                    Circle()
                        .fill(chip.isSelected ? Color.white.opacity(0.65) : Color(.tertiaryLabel))
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                }
                Text(verbatim: chip.title ?? L10nKey.sessionsFilterAll.string)
                    .font(.subheadline.weight(chip.isSelected ? .semibold : .regular))
                    .lineLimit(1)
                if chip.needsAttention {
                    Circle()
                        .fill(Color.orange)
                        .frame(width: 6, height: 6)
                        .accessibilityLabel(Text(L10nKey.sessionsNeedsConfirmation.key))
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .foregroundStyle(
                chip.isSelected
                    ? Color.white
                    : (chip.isAll || chip.isOnline ? Color.primary : Color.secondary)
            )
            .background(
                chip.isSelected ? Color.accentColor : Color(.secondarySystemFill),
                in: Capsule()
            )
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(chip.isSelected ? .isSelected : [])
        .accessibilityIdentifier("sessions.agentChip.\(chip.id)")
    }
}

/// Cloud-only feedback for a host switch started from the switcher menu.
/// The paired root has no directory-level error banner, so a failed connect
/// would otherwise be silent; a quota error still reaches the device sheet
/// through the same model state the directory uses. The error/quota decision
/// itself is unit-tested on `CloudHostSwitcherPresentation`; this is the thin
/// renderer.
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
