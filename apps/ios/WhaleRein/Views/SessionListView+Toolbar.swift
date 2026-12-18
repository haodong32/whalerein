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
        }

        if !eligibleCloudHosts.isEmpty, let cloud {
            Section(L10n.cloudDirectoryAvailableToConnect.key) {
                ForEach(eligibleCloudHosts) { candidate in
                    Button {
                        Task { await cloud.connect(candidate) }
                    } label: {
                        Label(
                            candidate.displayName.isEmpty ? candidate.shortHostId : candidate.displayName,
                            systemImage: "plus.circle"
                        )
                    }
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

    var toolbar: some ToolbarContent {
        ToolbarItemGroup(placement: .topBarTrailing) {
            if bridge.hosts.count > 1 || !eligibleCloudHosts.isEmpty {
                Menu {
                    hostSwitcherMenuContent
                } label: {
                    Image(systemName: "desktopcomputer")
                }
                .accessibilityLabel(Text(L10n.hostsPicker.key))
                .accessibilityIdentifier("sessions.hostSwitcher")
            }

            if let host, bridge.canCreateSession(hostId: host.hostId) {
                Button {
                    openCreateSheet(for: host)
                } label: {
                    Image(systemName: "square.and.pencil")
                }
                .disabled(!hostIsOnline)
                .accessibilityLabel(Text(L10n.sessionsCreateTitle.key))
                .accessibilityIdentifier("sessions.create")
            }
            Button(action: onSettings) {
                Image(systemName: "gearshape")
            }
            .accessibilityLabel(Text(L10n.hostsSettings.key))
            .accessibilityIdentifier("sessions.settings")
        }
    }
}
