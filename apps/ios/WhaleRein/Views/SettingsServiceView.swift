// Service-mode secondary page: a native Form list of selectable service
// options with one explicit confirmation before switching. Private-CA import
// and removal stay out of Settings entirely.

import SwiftUI

struct SettingsServiceView: View {
    let serviceSelection: ServiceSelectionContext

    @State private var pending: AppServiceOption?
    @State private var showConfirmation = false
    @State private var isSwitching = false
    @State private var errorKey: L10nKey?

    /// Staging and Local remain developer-only and never appear in Settings.
    private var options: [AppServiceOption] {
        serviceSelection.options.filter { $0.environment != .staging && $0.environment != .local }
    }

    private func isActive(_ option: AppServiceOption) -> Bool {
        serviceSelection.activeInstance?.id == option.id
            || (option.kind == .createStaging && serviceSelection.activeInstance?.environment == .staging)
    }

    var body: some View {
        Group {
            if serviceSelection.configuration == nil {
                ServiceConfigurationFailureView(retry: serviceSelection.retryConfiguration)
            } else {
                formContent
            }
        }
        .navigationTitle(L10n.settingsServiceModeTitle.key)
        .inlineNavigationTitle()
    }

    private var formContent: some View {
        Form {
            Section {
                ForEach(options) { option in
                    optionRow(option)
                }
                if isSwitching {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(L10n.serviceSwitching.key)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    .accessibilityIdentifier("settings.service.switching")
                }
                if let errorKey {
                    Label {
                        Text(errorKey.key)
                    } icon: {
                        Image(systemName: "exclamationmark.triangle.fill")
                    }
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("settings.service.error")
                }
            } footer: {
                Text(L10n.settingsServiceModeNote.key)
            }
        }
        .alert(
            L10n.serviceSwitchTitle.string,
            isPresented: $showConfirmation,
            presenting: pending
        ) { option in
            Button(L10n.commonCancel.key, role: .cancel) {
                pending = nil
            }
            Button(L10n.serviceSwitchAction.key) {
                pending = nil
                Task { await switchTo(option) }
            }
            .accessibilityIdentifier("settings.service.confirm")
        } message: { _ in
            Text(L10n.serviceSwitchMessage.key)
        }
    }

    private func optionRow(_ option: AppServiceOption) -> some View {
        let active = isActive(option)
        return Button {
            guard !active else { return }
            pending = option
            showConfirmation = true
        } label: {
            HStack {
                Text(option.titleKey.key)
                    .foregroundStyle(.primary)
                Spacer()
                if active {
                    Image(systemName: "checkmark")
                        .foregroundStyle(.tint)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(active || isSwitching)
        .accessibilityIdentifier("settings.service.option.\(option.id)")
        .accessibilityValue(active ? L10n.serviceActive.string : "")
    }

    private func switchTo(_ option: AppServiceOption) async {
        guard !isSwitching else { return }
        isSwitching = true
        errorKey = nil
        let code = await serviceSelection.actions.switchToService(option)
        if let code {
            errorKey = L10nKey.errorKey(for: code)
        }
        isSwitching = false
    }
}

struct SettingsSignOutSection: View {
    let cloud: CloudSignInModel?
    let isBusy: Bool
    @Binding var confirmSignOut: Bool

    var body: some View {
        if cloud?.account != nil {
            Section {
                Button(role: .destructive) {
                    confirmSignOut = true
                } label: {
                    Text(L10n.cloudSignOut.key)
                }
                .disabled(isBusy || cloud?.isSigningOut == true)
                .accessibilityIdentifier("settings.cloudSignOut")
                if cloud?.isSigningOut == true {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(L10n.settingsSignOutWorking.key)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    .accessibilityIdentifier("settings.cloudSignOut.progress")
                }
                if let errorKey = cloud?.signOutErrorKey {
                    Text(errorKey.key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("settings.cloudSignOutError")
                }
            }
        }
    }
}
