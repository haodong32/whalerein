import SwiftUI

struct SettingsDiagnosticsSection: View {
    @Binding var showDiagnostics: Bool

    var body: some View {
        Section(L10n.settingsDiagnosticsTitle.key) {
            Text(L10n.settingsDiagnosticsBody.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
            Button {
                showDiagnostics = true
            } label: {
                Label(L10n.settingsDiagnosticsOpen.key, systemImage: "stethoscope")
            }
            .accessibilityIdentifier("settings.diagnostics.open")
        }
    }
}
