// Settings: paired self-hosted computers for the active Standalone instance.
//
// Each row opens a detail page with the Host fingerprint and Access origin and
// offers "remove this computer only". The page also manages the self-signed CA
// and states that self-hosted mode has no official push channel.

import SwiftUI
import UniformTypeIdentifiers
import WhaleReinMobile

struct SettingsStandaloneHostsView: View {
    let model: StandaloneHostsModel
    var onAddComputer: () -> Void

    @State private var isImportingCA = false

    var body: some View {
        Form {
            computersSection
            caSection
            noPushSection
        }
        .navigationTitle(L10n.settingsStandaloneHostsTitle.string)
        .inlineNavigationTitle()
        .fileImporter(
            isPresented: $isImportingCA,
            allowedContentTypes: caContentTypes,
            allowsMultipleSelection: false
        ) { result in
            importSelectedCA(result)
        }
        .task {
            model.cancelRemoval()
        }
    }

    private var computersSection: some View {
        Section {
            if model.empty {
                Text(L10n.settingsStandaloneHostsEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.standaloneHosts.empty")
            } else {
                ForEach(model.hosts) { host in
                    NavigationLink {
                        StandaloneHostDetailView(model: model, hostId: host.hostId)
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: "desktopcomputer")
                                .foregroundStyle(.secondary)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(verbatim: model.displayName(for: host))
                                Text(model.statusKey(for: host).key)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    .accessibilityIdentifier("settings.standaloneHosts.host.\(host.hostId)")
                }
            }
            Button(action: onAddComputer) {
                Label(L10n.settingsAddHost.key, systemImage: "qrcode")
            }
            .accessibilityIdentifier("settings.addHost")
        } header: {
            Text(L10n.settingsStandaloneHostsTitle.key)
        } footer: {
            Text(L10nKey.settingsConnectedComputersFooter.key)
        }
    }

    private var caSection: some View {
        Section {
            Text(model.caStatusKey.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("settings.standaloneHosts.caStatus")
            Button {
                isImportingCA = true
            } label: {
                Label(L10n.settingsStandaloneHostsCAImport.key, systemImage: "checkmark.seal")
            }
            .disabled(model.isWorking)
            .accessibilityIdentifier("settings.standaloneHosts.caImport")
            if model.hasCA {
                Button(role: .destructive) {
                    Task { await model.removeCA() }
                } label: {
                    Label(L10n.settingsStandaloneHostsCARemove.key, systemImage: "trash")
                }
                .disabled(model.isWorking)
                .accessibilityIdentifier("settings.standaloneHosts.caRemove")
            }
            if model.isWorking {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L10n.settingsStandaloneHostsWorking.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("settings.standaloneHosts.working")
            }
            if let errorKey = model.errorKey {
                Text(errorKey.key)
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("settings.standaloneHosts.error")
            }
        } header: {
            Text(L10n.settingsStandaloneHostsCASection.key)
        } footer: {
            Text(L10n.settingsStandaloneHostsCANote.key)
        }
    }

    private var noPushSection: some View {
        Section {
            Label {
                Text(L10n.settingsStandaloneHostsNoPushNote.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } icon: {
                Image(systemName: "bell.slash")
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("settings.standaloneHosts.noPush")
        }
    }

    private var caContentTypes: [UTType] {
        var types: [UTType] = [.plainText]
        if let pem = UTType(filenameExtension: "pem") { types.insert(pem, at: 0) }
        if let crt = UTType(filenameExtension: "crt") { types.insert(crt, at: 0) }
        return types
    }

    private func importSelectedCA(_ result: Result<[URL], Error>) {
        guard case .success(let urls) = result, let url = urls.first else { return }
        let access = url.startAccessingSecurityScopedResource()
        defer {
            if access { url.stopAccessingSecurityScopedResource() }
        }
        guard let data = try? Data(contentsOf: url),
              let pem = String(data: data, encoding: .utf8) else { return }
        Task { await model.importCA(pem: pem) }
    }
}
