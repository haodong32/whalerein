// Settings: one paired self-hosted computer.
//
// Shows the name, Host fingerprint and Access origin and offers "remove this
// computer only" behind an explicit confirmation. Removing one computer never
// touches the others (Core keeps their pins and cache rows).

import SwiftUI
import WhaleReinMobile

struct StandaloneHostDetailView: View {
    let model: StandaloneHostsModel
    let hostId: String

    @Environment(\.dismiss) private var dismiss
    @State private var showsRemovalConfirmation = false

    private var host: HostRow? { model.host(hostId) }

    var body: some View {
        Form {
            if let host {
                Section {
                    labeledValue(L10n.settingsStandaloneHostsName, value: model.displayName(for: host))
                        .accessibilityIdentifier("settings.standaloneHosts.detail.name")
                    labeledValue(
                        L10n.settingsStandaloneHostsAccessOrigin,
                        value: model.accessOrigin(for: host) ?? L10n.settingsStatusUnavailable.string
                    )
                    .accessibilityIdentifier("settings.standaloneHosts.detail.accessOrigin")
                    VStack(alignment: .leading, spacing: 4) {
                        Text(L10n.settingsStandaloneHostsFingerprint.key)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Text(verbatim: host.fingerprint.isEmpty ? L10n.settingsStatusUnavailable.string : host.fingerprint)
                            .font(.system(.footnote, design: .monospaced))
                            .textSelection(.enabled)
                            .accessibilityIdentifier("settings.standaloneHosts.detail.fingerprint")
                    }
                    LabeledContent(L10n.hostsTitle.key) {
                        Text(model.statusKey(for: host).key)
                            .foregroundStyle(.secondary)
                    }
                }
                Section {
                    Button(role: .destructive) {
                        model.requestRemoval(hostId: host.hostId)
                        showsRemovalConfirmation = true
                    } label: {
                        Label(L10n.settingsStandaloneHostsRemove.key, systemImage: "minus.circle")
                    }
                    .disabled(model.isWorking)
                    .accessibilityIdentifier("settings.standaloneHosts.remove")
                } footer: {
                    Text(L10n.settingsStandaloneHostsRemoveNote.key)
                }
                if let errorKey = model.errorKey {
                    Section {
                        Text(errorKey.key)
                            .font(.footnote)
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("settings.standaloneHosts.detail.error")
                    }
                }
            } else {
                Text(L10n.settingsStandaloneHostsEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.standaloneHosts.detail.missing")
            }
        }
        .navigationTitle(L10n.settingsStandaloneHostsDetailTitle.string)
        .inlineNavigationTitle()
        .alert(
            L10n.settingsStandaloneHostsRemoveConfirmTitle.string,
            isPresented: $showsRemovalConfirmation,
            presenting: host
        ) { host in
            Button(L10n.commonCancel.key, role: .cancel) {
                model.cancelRemoval()
            }
            Button(L10n.settingsStandaloneHostsRemove.key, role: .destructive) {
                let targetHostId = host.hostId
                Task {
                    if await model.performRemoval(hostId: targetHostId) {
                        dismiss()
                    }
                }
            }
            .accessibilityIdentifier("settings.standaloneHosts.removeConfirm")
        } message: { _ in
            Text(L10n.settingsStandaloneHostsRemoveConfirmMessage.string)
        }
        .onChange(of: showsRemovalConfirmation) { _, presented in
            if !presented { model.cancelRemoval() }
        }
    }

    private func labeledValue(_ label: L10nKey, value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label.key)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(verbatim: value)
        }
    }
}
