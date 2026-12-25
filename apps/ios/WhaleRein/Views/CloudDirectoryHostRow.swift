// One computer in the Cloud directory. The Host connection is authoritative
// once it has a snapshot; Cloud presence is only the pre-probe fallback.

import SwiftUI
import WhaleReinMobile

struct CloudDirectoryHostRow: View {
    let cloud: CloudSignInModel
    let host: CloudDirectoryHostEntry
    let hostIdLabel: String
    var showDisambiguator: Bool = false
    /// Removal is destructive and remote, so the directory owns the
    /// confirmation prompt; the row only requests it.
    let onRequestRemove: (CloudDirectoryHostEntry) -> Void
    @State private var showsHostID = false

    var body: some View {
        Group {
            if canActivate {
                Button(action: activate) {
                    rowContent
                }
                .buttonStyle(.plain)
                .disabled(isActivationDisabled)
            } else {
                rowContent
            }
        }
        .contextMenu {
            Button {
                showsHostID = true
            } label: {
                Label(L10n.cloudHostID.key, systemImage: "info.circle")
            }
            // Core decides whether this row may be removed: removal is offered
            // exactly while the computer is not displayed online.
            if host.canRemove {
                Button(role: .destructive) {
                    onRequestRemove(host)
                } label: {
                    Label(L10n.cloudHostRemove.key, systemImage: "trash")
                }
                .disabled(cloud.directory.removingHostId != nil)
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

    private var rowContent: some View {
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: "desktopcomputer")
                .font(.title3)
                .foregroundStyle(isOnline ? Color.primary : Color.secondary)
                .frame(width: 28)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: host.displayName.isEmpty ? hostIdLabel : host.displayName)
                    .font(.body.weight(.medium))
                    .foregroundStyle(canActivate ? Color.primary : Color.secondary)
                    .lineLimit(1)
                HStack(spacing: 5) {
                    if isTransientState {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(.secondary)
                            .frame(width: 12, height: 12)
                            .accessibilityHidden(true)
                    } else {
                        Circle()
                            .fill(isOnline ? Color.green : Color(.tertiaryLabel))
                            .frame(width: 6, height: 6)
                            .accessibilityHidden(true)
                    }
                    Text(stateKey.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if showDisambiguator && !host.displayName.isEmpty {
                        Text(verbatim: "· \(hostIdLabel)")
                            .font(.caption)
                            .foregroundStyle(.tertiary)
                            .lineLimit(1)
                    }
                }
            }
            Spacer(minLength: 8)
            trailingAccessory
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }

    private var isConnecting: Bool {
        cloud.directory.isConnectingHostId == host.hostId
    }

    private var canActivate: Bool {
        switch host.access {
        case .authorized:
            return true
        case .eligible(let online):
            return online
        case .unavailable:
            return false
        }
    }

    private var isActivationDisabled: Bool {
        if !cloud.directory.isFresh {
            return true
        }
        if case .eligible = host.access {
            return cloud.directory.isConnectingHostId != nil
        }
        return false
    }

    private func activate() {
        switch host.access {
        case .authorized:
            cloud.directory.openHost(host)
        case .eligible(let online) where online:
            Task { await cloud.directory.connect(host) }
        case .eligible, .unavailable:
            break
        }
    }

    /// Whether the row renders the settled online treatment. A transient
    /// connection shows its own progress state even when Core's displayed
    /// signal is not online; the removal decision reads `host.canRemove`.
    private var isOnline: Bool {
        host.displayedOnline && !isTransientState
    }

    private var isTransientState: Bool {
        stateKey == .conversationConnectionConnecting
            || stateKey == .conversationConnectionReconnecting
    }

    @ViewBuilder
    private var trailingAccessory: some View {
        if canActivate && !isConnecting {
            Image(systemName: "chevron.right")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(.tertiary)
                .accessibilityHidden(true)
        }
    }

    private var stateKey: L10nKey {
        if isConnecting {
            return .conversationConnectionConnecting
        }
        switch host.displayState {
        case .online:
            return .cloudHostOnline
        case .offline:
            return .cloudHostOffline
        case .connecting:
            return .conversationConnectionConnecting
        case .reconnecting:
            return .conversationConnectionReconnecting
        case .connectionError(let code):
            return L10nKey.hostConnectionErrorKey(for: code)
        case .unavailable:
            return .cloudHostUnavailable
        }
    }
}
