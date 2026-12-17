// Support and security sections of Settings.

import SwiftUI
import WhaleReinMobile

extension SettingsView {
    var supportGroup: some View {
        Section(L10n.settingsSupportGroup.key) {
            Button {
                showDiagnostics = true
            } label: {
                Label(L10n.settingsDiagnosticsOpen.key, systemImage: "stethoscope")
            }
            .accessibilityIdentifier("settings.diagnostics.open")
            Button {
                Task {
                    await diagnostics.load()
                    await diagnostics.share()
                }
            } label: {
                Label(L10n.settingsExportDiagnostics.key, systemImage: "square.and.arrow.up")
            }
            .disabled(diagnostics.capture != nil && !diagnostics.canShare)
            .accessibilityIdentifier("settings.exportDiagnostics")
            if let errorKey = diagnostics.errorKey {
                Text(errorKey.key).font(.footnote).foregroundStyle(.red)
            }
            if let url = settings.state.logExport.fileURL {
                ShareLink(item: url) {
                    Label(L10n.settingsShareLogs.key, systemImage: "square.and.arrow.up")
                }
            } else {
                Button {
                    Task { await settings.prepareLogExport() }
                } label: {
                    Label(L10n.settingsExportLogs.key, systemImage: "doc.text")
                }
                .disabled(settings.state.logExport == .preparing)
                .accessibilityIdentifier("settings.exportLogs")
            }
            #if DEBUG
            Button(action: onDeveloperTools) {
                HStack {
                    Label(L10n.settingsDeveloper.key, systemImage: "hammer")
                    Spacer()
                    Text(verbatim: "DEBUG")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .accessibilityIdentifier("settings.developer")
            #endif
        }
    }

    var securityGroup: some View {
        Section(L10n.settingsSecurityGroup.key) {
            if cloud?.account != nil {
                Button(role: .destructive, action: onSignOutCloud) { Text(L10n.cloudSignOut.key) }
                    .accessibilityIdentifier("settings.cloudSignOut")
                    .disabled(settings.isBusy)
            }
            Button(role: .destructive) { settings.requestConfirmation(.forgetDevice) } label: {
                Text(L10n.settingsForget.key)
            }
            .disabled(settings.isBusy)
            .accessibilityIdentifier("settings.forget")
            Button(role: .destructive) { settings.requestConfirmation(.revokeDevice) } label: {
                Text(L10n.settingsRevoke.key)
            }
            .disabled(settings.isBusy)
            .accessibilityIdentifier("settings.revoke")
            if let statusKey = settings.statusKey {
                Text(statusKey.key).font(.footnote).foregroundStyle(.secondary)
            }
            if let errorKey = settings.errorKey {
                Text(errorKey.key).font(.footnote).foregroundStyle(.red)
            }
        }
    }
}
