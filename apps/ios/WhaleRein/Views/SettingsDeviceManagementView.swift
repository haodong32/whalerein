// Device-management secondary page: confirmed forget/revoke actions and the
// status/error footnotes shared with the settings model.

import SwiftUI

enum SettingsDeviceManagementPresentation {
    static func progressKey(for phase: SettingsPhase) -> L10nKey? {
        if case .performing = phase { return .settingsDeviceManagementWorking }
        return nil
    }

    static func isActionDisabled(phase: SettingsPhase) -> Bool {
        if case .performing = phase { return true }
        return false
    }
}

struct SettingsDeviceManagementView: View {
    let settings: SettingsModel

    private var pendingAction: SettingsAction? { settings.state.pendingConfirmation }

    var body: some View {
        Form {
            Section {
                Button(role: .destructive) {
                    settings.requestConfirmation(.forgetDevice)
                } label: {
                    Text(L10n.settingsForget.key)
                }
                .disabled(settings.isBusy)
                .accessibilityIdentifier("settings.forget")
            } header: {
                Text(L10n.settingsDeviceManagementResetSection.key)
            } footer: {
                Text(L10n.settingsForgetNote.key)
            }

            Section {
                Button(role: .destructive) {
                    settings.requestConfirmation(.revokeDevice)
                } label: {
                    Text(L10n.settingsRevoke.key)
                }
                .disabled(settings.isBusy)
                .accessibilityIdentifier("settings.revoke")
            } header: {
                Text(L10n.settingsDeviceManagementRevokeSection.key)
            } footer: {
                Text(L10n.settingsRevokeNote.key)
            }

            if let progressKey = SettingsDeviceManagementPresentation.progressKey(
                for: settings.state.phase
            ) {
                Section {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(progressKey.key)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    .accessibilityIdentifier("settings.deviceManagement.progress")
                }
            }
            if let statusKey = settings.statusKey {
                Section {
                    Text(statusKey.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("settings.deviceManagement.status")
                }
            }
            if let errorKey = settings.errorKey {
                Section {
                    Text(errorKey.key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("settings.deviceManagement.error")
                }
            }
        }
        .navigationTitle(L10n.settingsDeviceManagement.key)
        .inlineNavigationTitle()
        .alert(
            pendingAction == .revokeDevice
                ? L10n.settingsRevokeConfirm.string
                : L10n.settingsForgetConfirm.string,
            isPresented: Binding(
                get: { pendingAction != nil },
                set: { if !$0 { settings.cancelConfirmation() } }
            )
        ) {
            Button(L10n.commonCancel.key, role: .cancel) {
                settings.cancelConfirmation()
            }
            Button(
                pendingAction == .revokeDevice
                    ? L10n.settingsRevoke.string
                    : L10n.settingsForget.string,
                role: .destructive
            ) {
                guard let action = pendingAction else { return }
                Task { await settings.perform(action) }
            }
            .accessibilityIdentifier("settings.confirm")
        }
        .onAppear { settings.clearOutcome() }
    }
}
