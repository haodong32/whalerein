// One computer in the Cloud directory. The Host connection is authoritative
// once it has a snapshot; Cloud presence is only the pre-probe fallback.

import SwiftUI

struct CloudDirectoryHostRow: View {
    let cloud: CloudSignInModel
    let host: CloudDirectoryHost
    let hostIdLabel: String
    let appState: AppStateBridge?
    @State private var showsHostID = false

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: "desktopcomputer")
                .font(.title3)
                .foregroundStyle(isOnline ? Color.primary : Color.secondary)
                .frame(width: 28)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: host.displayName.isEmpty ? hostIdLabel : host.displayName)
                    .font(.body.weight(.medium))
                    .lineLimit(1)
                HStack(spacing: 5) {
                    Circle()
                        .fill(isOnline ? Color.green : Color(.tertiaryLabel))
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                    Text(stateKey.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 8)
            action
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
        .contextMenu {
            Button {
                showsHostID = true
            } label: {
                Label(L10n.cloudHostID.key, systemImage: "info.circle")
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("cloud.host.\(host.hostId)")
        .alert(L10n.cloudHostID.key, isPresented: $showsHostID) {
            Button(L10n.cloudHostIDCopy.key) {
                PlatformPasteboard.setString(host.hostId)
            }
            Button(L10n.commonClose.key, role: .cancel) {}
        } message: {
            Text(verbatim: host.hostId)
        }
    }

    private var isOnline: Bool {
        stateKey == .cloudHostOnline || stateKey == .cloudHostEligible
    }

    @ViewBuilder
    private var action: some View {
        switch host.access {
        case .authorized:
            Button(L10n.cloudHostOpen.key) {
                cloud.openHost(host)
            }
            .glassButtonStyle(controlSize: .small)
            .disabled(!cloud.isDirectoryFresh)
            .accessibilityIdentifier("cloud.host.open.\(host.hostId)")
        case .eligible(let online) where online:
            Button {
                Task { await cloud.connect(host) }
            } label: {
                if cloud.isConnectingHostId == host.hostId {
                    ProgressView().controlSize(.small)
                } else {
                    Text(L10n.cloudHostConnect.key)
                }
            }
            .glassButtonStyle(prominent: true, controlSize: .small)
            .disabled(cloud.isConnectingHostId != nil || !cloud.isDirectoryFresh)
            .accessibilityIdentifier("cloud.host.connect.\(host.hostId)")
        case .eligible, .unavailable:
            EmptyView()
        }
    }

    private var stateKey: L10nKey {
        switch host.access {
        case .authorized(let online):
            // Once the Host connection has a snapshot, it is authoritative and
            // Cloud presence never overrides it.
            if let appState, appState.hasHostSnapshot(host.hostId) {
                switch appState.hostStatus(for: host.hostId) {
                case .connected, .degraded:
                    return .cloudHostOnline
                case .unknown, .connecting:
                    return .conversationConnectionConnecting
                case .reconnecting:
                    return .conversationConnectionReconnecting
                case .disconnected, .offline:
                    return .cloudHostOffline
                case .unavailable(let code):
                    return L10nKey.hostConnectionErrorKey(for: code)
                }
            }
            return online ? .cloudHostOnline : .cloudHostOffline
        case .eligible(let online):
            return online ? .cloudHostEligible : .cloudHostOffline
        case .unavailable:
            return .cloudHostUnavailable
        }
    }
}
