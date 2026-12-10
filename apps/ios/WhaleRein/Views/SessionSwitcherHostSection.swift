// Host picker and create entry for the session switcher.

import SwiftUI

struct SessionSwitcherCreateButton: View {
    let models: SessionSwitcherModels
    @Binding var managementSheet: SessionManagementSheet?

    @ViewBuilder
    var body: some View {
        if let host = models.currentHost, models.appState?.canCreateSession(hostId: host.hostId) == true {
            Button {
                managementSheet = .create(hostId: host.hostId)
            } label: {
                Image(systemName: "plus")
            }
            .accessibilityLabel(L10nKey.sessionsCreateTitle.key)
            .accessibilityIdentifier("sessions.create")
        }
    }
}

struct SessionSwitcherHostSection: View {
    let models: SessionSwitcherModels
    let actions: SessionSwitcherActions
    var body: some View {
        Section {
            if models.hosts.hosts.isEmpty {
                switch models.hosts.loadState {
                case .idle, .loading:
                    HStack(spacing: 10) {
                        ProgressView()
                        Text(L10n.commonLoading.key)
                            .foregroundStyle(.secondary)
                    }
                    .accessibilityIdentifier("hosts.loading")
                case .failed(let code):
                    VStack(alignment: .leading, spacing: 8) {
                        Text(L10n.hostsLoadError.key)
                            .font(.headline)
                        Text(L10nKey.errorKey(for: code).key)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        Button(L10n.commonRetry.key) {
                            Task { await actions.refresh() }
                        }
                        .accessibilityIdentifier("hosts.retry")
                    }
                case .loaded:
                    Text(L10n.hostsEmpty.key)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("hosts.empty")
                }
            } else {
                hostPicker
                agentSelection
                if case .failed = models.hosts.loadState {
                    HStack {
                        Text(L10n.hostsLoadError.key)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button(L10n.commonRetry.key) { Task { await actions.refresh() } }
                            .accessibilityIdentifier("hosts.retry")
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var agentSelection: some View {
        if let bridge = models.appState, bridge.sessionHostId == models.currentHost?.hostId {
            let agents = bridge.sessionAgents
            if agents.count > 1 {
                Picker(L10nKey.sessionsCreateAgent.key, selection: Binding(
                    get: { bridge.selectedAgentId },
                    set: { bridge.selectedAgentId = $0 }
                )) {
                    Text(L10nKey.sessionsAllAgents.key).tag(nil as String?)
                    ForEach(agents) { agent in
                        Text(verbatim: agent.name).tag(Optional(agent.agentId))
                    }
                }
                .accessibilityIdentifier("sessions.agentPicker")
            } else if let agent = agents.first {
                LabeledContent {
                    Text(verbatim: agent.name)
                } label: {
                    Text(L10nKey.sessionsCreateAgent.key)
                }
                .accessibilityIdentifier("sessions.agent")
            }
        }
    }

    private var hostPicker: some View {
        Menu {
            ForEach(models.hosts.hosts) { host in
                Button {
                    Task { await actions.selectHost(host.hostId) }
                } label: {
                    if models.hosts.selectedHostId == host.hostId {
                        Label(host.hostId, systemImage: "checkmark")
                    } else {
                        Text(verbatim: host.hostId)
                    }
                }
                .accessibilityIdentifier("host.row.\(host.hostId)")
            }
        } label: {
            HStack(spacing: 10) {
                Image(systemName: currentHostSymbol)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                Text(verbatim: models.currentHost?.hostId ?? L10n.hostsPicker.string)
                    .font(.body)
                    .foregroundStyle(.primary)
                Spacer(minLength: 8)
                Text(hostStatusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(true)
            }
            .contentShape(Rectangle())
            .foregroundStyle(.primary)
        }
        .tint(.primary)
        .accessibilityIdentifier("host.picker")
        .accessibilityLabel(Text(L10n.hostsPicker.key))
        .accessibilityValue(Text(hostPickerAccessibilityValue))
    }

    /// One authoritative status: the Host connection once a snapshot exists,
    /// then the discovery presence hint only before the first snapshot.
    private func hostStatus(_ host: HostSummary) -> HostConnectionStatus {
        models.appState?.hostStatus(for: host.hostId, fallbackOnline: host.online)
            ?? (host.online ? .connected : .offline)
    }

    private var currentHostSymbol: String {
        guard let host = models.currentHost else { return "wifi.slash" }
        return hostStatus(host).symbol
    }

    private var hostStatusText: String {
        guard let host = models.currentHost else { return "" }
        return hostStatus(host).presenceKey.string
    }

    private var hostPickerAccessibilityValue: String {
        guard let host = models.currentHost else { return "" }
        var parts = [host.hostId, hostStatus(host).presenceKey.string]
        if models.hosts.selectedHostId == host.hostId {
            parts.append(L10n.hostsSelected.string)
        }
        return parts.joined(separator: ", ")
    }
}
