// Support secondary page: the diagnostic report preview and one-tap app-log
// export that hands the prepared file straight to the system share sheet.

import SwiftUI

struct SettingsSupportView: View {
    let diagnostics: DiagnosticsModel
    let settings: SettingsModel

    @Environment(\.runtimeDisplayContext) private var runtimeDisplayContext
    @State private var showDiagnostics = false

    /// Identity is the prepared file URL, so a redraw cannot re-present it.
    private struct LogShareFile: Identifiable {
        let url: URL
        var id: URL { url }
    }

    var body: some View {
        Form {
            diagnosticsSection
            logsSection
        }
        .navigationTitle(L10n.settingsSupportTitle.key)
        .inlineNavigationTitle()
        .sheet(isPresented: $showDiagnostics) {
            DiagnosticsView(model: diagnostics)
                .modifier(runtimeMarker)
                .privacyShieldFromEnvironment()
        }
        .sheet(item: Binding(
            get: { settings.logShareURL.map(LogShareFile.init(url:)) },
            set: { if $0 == nil { settings.dismissLogShare() } }
        )) { file in
            ShareSheet(url: file.url) { completed in
                settings.completeLogShare(completed: completed)
            }
        }
        .onDisappear {
            // Leaving the page must not leave a prepared snapshot that would
            // re-present the share sheet on the next visit.
            settings.dismissLogShare()
        }
    }

    private var diagnosticsSection: some View {
        Section {
            Button(L10n.settingsDiagnosticsOpen.key) {
                showDiagnostics = true
            }
            .accessibilityIdentifier("settings.support.diagnostics")
        } header: {
            Text(L10n.settingsSupportDiagnosticsSection.key)
        } footer: {
            Text(L10n.settingsSupportDiagnosticsNote.key)
        }
    }

    private var logsSection: some View {
        Section {
            Button {
                Task { await settings.prepareLogExport() }
            } label: {
                Label(L10n.settingsSupportExportLogs.key, systemImage: "square.and.arrow.up")
            }
            .disabled(settings.isPreparingLogExport)
            .accessibilityIdentifier("settings.support.exportLogs")
            if settings.isPreparingLogExport {
                ProgressView()
                    .accessibilityIdentifier("settings.support.exportLogs.progress")
            }
            if settings.logExportFailed {
                Text(L10n.settingsExportLogsFailed.key)
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("settings.support.exportLogs.failed")
            }
        } header: {
            Text(L10n.settingsSupportLogsSection.key)
        } footer: {
            Text(L10n.settingsSupportLogsNote.key)
        }
    }

    private var runtimeMarker: RuntimeContextMarker {
        RuntimeContextMarker(
            environment: runtimeDisplayContext.environment,
            isFixture: runtimeDisplayContext.isFixture,
            hidesDeveloperStatus: runtimeDisplayContext.hidesDeveloperStatus
        )
    }
}
