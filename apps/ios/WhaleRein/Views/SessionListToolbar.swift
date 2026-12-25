// Host switcher menu and trailing toolbar items for the session list.
//
// The toolbar receives the screen's Host/Cloud projections and actions; it
// owns no state of its own.

import SwiftUI
import WhaleReinMobile

/// Navigation-bar controls for the session list: the Host switcher menu, the
/// Settings entry and the bottom-bar compose button.
struct SessionListToolbar: ToolbarContent {
    let bridge: AppStateBridge
    let cloud: CloudSignInModel?
    let host: HostRow?
    let cloudSwitcher: CloudHostSwitcherPresentation
    let onSelectHost: (String) async -> Void
    let onAddHost: (() -> Void)?
    let onSettings: () -> Void
    let onCreate: (HostRow) -> Void

    var body: some ToolbarContent {
        ToolbarItemGroup(placement: .topBarTrailing) {
            Menu {
                hostSwitcherMenuContent
            } label: {
                Image(systemName: "desktopcomputer")
            }
            .accessibilityLabel(Text(L10n.hostsTitle.key))
            .accessibilityIdentifier("sessions.hostMenu")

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
            onCreate(host)
        } label: {
            Image(systemName: "square.and.pencil")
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
