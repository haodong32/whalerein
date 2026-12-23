// Host switcher menu and trailing toolbar items for SessionListView.

import SwiftUI
import WhaleReinMobile

extension SessionListView {
    var hostDisplayTitle: String {
        cleanHostName(host?.displayName ?? L10n.switcherTitle.string)
    }

    func cleanHostName(_ raw: String) -> String {
        if raw.hasSuffix(".local"), raw.count > 6 {
            return String(raw.dropLast(6))
        }
        return raw
    }

    @ViewBuilder
    var hostSwitcherMenuContent: some View {
        Section(L10n.hostsTitle.key) {
            ForEach(bridge.hosts) { candidate in
                let statusKey = bridge.hostStatus(for: candidate.hostId, fallbackOnline: candidate.online).presenceKey
                Button {
                    Task { await onSelectHost(candidate.hostId) }
                } label: {
                    Text(verbatim: cleanHostName(candidate.displayName))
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
                        : cleanHostName(candidate.displayName)
                    Button {
                        Task { await cloud.connect(candidate) }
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

    @ToolbarContentBuilder
    var toolbar: some ToolbarContent {
        ToolbarItem(placement: .topBarTrailing) {
            HStack(spacing: 14) {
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

    private func composeButton(for host: HostRow) -> some View {
        Button {
            openCreateSheet(for: host)
        } label: {
            Image(systemName: "square.and.pencil")
        }
        .disabled(!hostIsOnline || !bridge.canCreateSession(hostId: host.hostId))
        .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
        .accessibilityIdentifier("sessions.create")
    }
}
