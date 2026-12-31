// Host switcher title pill, Multi-Agent selector, overflow actions, Settings
// entry, and context-aware bottom compose bar for the session list.
//
// The toolbar receives the screen's Host/Cloud projections and actions; it
// owns no state of its own.

import SwiftUI
import WhaleReinMobile

/// Navigation-bar controls for the session list: the leading clickable Host
/// switcher pill (with optional Multi-Agent dropdown), trailing overflow +
/// Settings, and the bottom-bar search + context-aware compose button.
struct SessionListToolbar: ToolbarContent {
    let bridge: AppStateBridge
    let cloud: CloudSignInModel?
    let host: HostRow?
    let hostPresentation: SessionConnectionPresentation
    let cloudSwitcher: CloudHostSwitcherPresentation
    let selectedWorkspace: WorkspaceSummaryView?
    let showsArchivedControl: Bool
    let onSelectHost: (String) async -> Void
    let onSelectAgent: (SessionAgentChipView) -> Void
    let onOpenDirectory: () -> Void
    let onToggleArchived: () -> Void
    let onRefresh: () -> Void
    let onAddHost: (() -> Void)?
    let onSettings: () -> Void
    let onCreate: (HostRow, WorkspaceSummaryView?) -> Void

    var body: some ToolbarContent {
        ToolbarItem(placement: .topBarLeading) {
            hostSwitcherPill
        }

        ToolbarItemGroup(placement: .topBarTrailing) {
            if host != nil {
                Menu {
                    if bridge.isMultiAgent, !bridge.sessionAgentChips.isEmpty {
                        Section {
                            ForEach(bridge.sessionAgentChips, id: \.id) { chip in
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
                        }
                    }
                    Section {
                        if !bridge.sessionWorkspaces.isEmpty {
                            Button(action: onOpenDirectory) {
                                Label(L10n.sessionsModeProjects.key, systemImage: "folder")
                            }
                            .accessibilityIdentifier("sessions.moreMenu.projects")
                        }
                        if showsArchivedControl {
                            Button(action: onToggleArchived) {
                                Label(
                                    bridge.showsArchived
                                        ? L10nKey.sessionsHideArchived.key
                                        : L10nKey.sessionsShowArchived.key,
                                    systemImage: "archivebox"
                                )
                            }
                            .accessibilityIdentifier("sessions.archivedToggle")
                        }
                        Button(action: onRefresh) {
                            Label(L10n.cloudRefresh.key, systemImage: "arrow.clockwise")
                        }
                    }
                } label: {
                    Image(systemName: "ellipsis")
                        .overlay(alignment: .topTrailing) {
                            if bridge.sessionAgentChips.contains(where: \.needsAttention) {
                                Circle()
                                    .fill(Color.orange)
                                    .frame(width: 6, height: 6)
                                    .offset(x: 3, y: -3)
                                    .accessibilityLabel(Text(L10nKey.sessionsNeedsConfirmation.key))
                            }
                        }
                }
                .accessibilityLabel(Text(L10n.sessionsMoreOptions.key))
                .accessibilityIdentifier("sessions.moreMenu")
            }

            Button(action: onSettings) {
                Image(systemName: "gearshape")
            }
            .accessibilityLabel(Text(L10n.hostsSettings.key))
            .accessibilityIdentifier("sessions.settings")
        }
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            DefaultToolbarItem(kind: .search, placement: .bottomBar)
            if let host {
                ToolbarSpacer(.flexible, placement: .bottomBar)
                ToolbarItem(placement: .bottomBar) {
                    composeButton(for: host)
                }
            }
        } else if let host {
            ToolbarItem(placement: .bottomBar) {
                HStack {
                    Spacer()
                    composeButton(for: host)
                }
            }
        }
        #else
        if let host {
            ToolbarItem(placement: .bottomBar) {
                HStack {
                    Spacer()
                    composeButton(for: host)
                }
            }
        }
        #endif
    }

    private var hasHostSwitcherChoices: Bool {
        !bridge.hosts.isEmpty || !cloudSwitcher.eligibleHosts.isEmpty || onAddHost != nil
    }

    @ViewBuilder
    private var hostSwitcherPill: some View {
        if hasHostSwitcherChoices {
            Menu {
                hostSwitcherMenuContent
            } label: {
                HStack(spacing: 6) {
                    if host != nil {
                        ConnectionStatusIndicator(presentation: hostPresentation, style: .iconOnly)
                    }
                    Text(verbatim: SessionListPresentation.hostDisplayTitle(host))
                        .font(.headline)
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                        .frame(maxWidth: 180, alignment: .leading)
                    Image(systemName: "chevron.down")
                        .font(.caption2.weight(.bold))
                        .foregroundStyle(.secondary)
                }
                .padding(.horizontal, 6)
                .padding(.vertical, 4)
                .modifier(LegacyHostPillBackgroundModifier())
                .contentShape(Capsule())
            }
            .accessibilityLabel(Text(L10n.hostsTitle.key))
            .accessibilityIdentifier("sessions.hostMenu")
        } else {
            Text(verbatim: SessionListPresentation.hostDisplayTitle(host))
                .font(.headline)
                .foregroundStyle(.primary)
                .lineLimit(1)
                .fixedSize()
                .padding(.horizontal, 6)
                .accessibilityIdentifier("sessions.hostMenu")
        }
    }

    @ViewBuilder
    private var hostSwitcherMenuContent: some View {
        Section(L10n.hostsTitle.key) {
            ForEach(bridge.hosts) { candidate in
                let statusKey = bridge.hostStatus(for: candidate.hostId, fallbackOnline: candidate.online).presenceKey
                Button {
                    Task { await onSelectHost(candidate.hostId) }
                } label: {
                    Text(verbatim: SessionListPresentation.cleanHostName(candidate.displayName))
                    Text(statusKey.key)
                    if candidate.hostId == host?.hostId {
                        Image(systemName: "checkmark")
                    }
                }
                .accessibilityIdentifier("sessions.hostMenu.\(candidate.hostId)")
            }

            if let cloud {
                let switcher = cloudSwitcher
                ForEach(switcher.eligibleHosts) { candidate in
                    let label = candidate.displayName.isEmpty
                        ? candidate.shortHostId
                        : SessionListPresentation.cleanHostName(candidate.displayName)
                    Button {
                        Task { await cloud.directory.connect(candidate) }
                    } label: {
                        Text(verbatim: label)
                        Text(switcher.statusKey(for: candidate).key)
                    }
                    .disabled(switcher.isSwitchDisabled(for: candidate))
                    .accessibilityIdentifier("sessions.hostMenu.\(candidate.hostId)")
                }
            }
        }

        if let onAddHost {
            Section {
                Button(action: onAddHost) {
                    Label(L10n.cloudPairSelfHosted.key, systemImage: "qrcode")
                }
            }
        }
    }

    private func composeButton(for host: HostRow) -> some View {
        Button {
            onCreate(host, selectedWorkspace)
        } label: {
            HStack(spacing: 5) {
                Image(systemName: "square.and.pencil")
                if let workspace = selectedWorkspace {
                    Text(verbatim: workspace.name)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Color.accentColor)
                        .lineLimit(1)
                        .frame(maxWidth: 72, alignment: .leading)
                }
            }
        }
        .disabled(!hostIsOnline(host) || !bridge.canCreateSession(hostId: host.hostId))
        // `⌘+N` is the standard "new item" shortcut on iPad and Mac Catalyst.
        .keyboardShortcut("n", modifiers: .command)
        .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
        .accessibilityIdentifier("sessions.create")
    }

    private func hostIsOnline(_ host: HostRow) -> Bool {
        bridge.hostStatus(for: host.hostId, fallbackOnline: host.online).isOnline
    }
}

/// Applies a capsule fill on pre-iOS 26 bars; iOS 26 wraps toolbar items in a
/// native Liquid Glass capsule automatically.
private struct LegacyHostPillBackgroundModifier: ViewModifier {
    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content
        } else {
            content.background(Color(.secondarySystemGroupedBackground), in: Capsule())
        }
    }
}

/// Hardware-keyboard `⌘+R` mirror for pull-to-refresh on the session list.
///
/// Uses a zero-sized transparent button so the shortcut is active only while
/// the list is showing Host content (not a Host-level overlay).
struct SessionListRefreshShortcutModifier: ViewModifier {
    let isEnabled: Bool
    let onRefresh: () async -> Void

    func body(content: Content) -> some View {
        content.background {
            if isEnabled {
                Button(L10n.cloudRefresh.key) {
                    Task { await onRefresh() }
                }
                .keyboardShortcut("r", modifiers: .command)
                .frame(width: 0, height: 0)
                .opacity(0)
                .accessibilityHidden(true)
            }
        }
    }
}
