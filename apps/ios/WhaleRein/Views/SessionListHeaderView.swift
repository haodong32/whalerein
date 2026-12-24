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
    let hostPresentation: SessionConnectionPresentation
    let chips: [SessionAgentChipView]
    let showsAgentChips: Bool
    let showsModePicker: Bool
    let viewMode: Binding<SessionListView.ViewMode>
    let onSelectAgent: (SessionAgentChipView) -> Void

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

    /// Connection badge for the selected Host. The loaded list owns the
    /// projected badge; while Core still lists another Host the caller passes
    /// the opening state instead of guessing.
    private var hostStatusStrip: some View {
        HStack(spacing: 8) {
            ConnectionStatusIndicator(presentation: hostPresentation, style: .full)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityIdentifier("sessions.hostStatus")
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
