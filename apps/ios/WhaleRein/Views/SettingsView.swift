// Native settings groups: account, computers, preferences, support & about,
// and the destructive sign-out action.

import SwiftUI
import WhaleReinMobile

struct SettingsView: View {
    let settings: SettingsModel
    /// Nil in previews/fixtures that do not assemble the notification runtime.
    var notifications: NotificationSettingsModel? = nil
    let diagnostics: DiagnosticsModel
    let account: AccountSettingsModel?
    let cloud: CloudSignInModel?
    let serviceSelection: ServiceSelectionContext
    let appState: AppStateBridge?
    /// Self-hosted computer list/detail model for the active Standalone instance.
    let standaloneHosts: StandaloneHostsModel
    let reasoningVisible: Bool
    let defaultRunningDelivery: AppDeliveryChoice
    let setReasoningVisible: (Bool) -> BootstrapError?
    let setDefaultRunningDelivery: (AppDeliveryChoice) -> BootstrapError?
    let onSignOutCloud: () -> Void
    /// True only for a Standalone instance. Cloud never shows invitation
    /// pairing, and its footer explains account-based computer discovery.
    let isStandalone: Bool
    /// Standalone-only invitation entry; `nil` in Cloud mode.
    let onAddHost: (() -> Void)?
    var onDeveloperTools: () -> Void = {}

    @Environment(\.dismiss) private var dismiss
    @State private var reasoningErrorKey: L10nKey?
    @State private var deliveryErrorKey: L10nKey?
    @State private var defaultHostErrorKey: L10nKey?
    @State private var confirmSignOut = false
    @AppStorage(MarkdownPreferences.wrapCodeLinesKey) private var wrapCodeLines = false

    private var accountEmail: String? { cloud?.account?.email }

    var body: some View {
        NavigationStack {
            Form {
                accountSection
                computersSection
                preferencesSection
                supportSection
                SettingsSignOutSection(
                    cloud: cloud,
                    isBusy: settings.isBusy,
                    confirmSignOut: $confirmSignOut
                )
            }
            .navigationTitle(L10n.settingsTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("settings.done")
                }
            }
            .alert(
                L10n.settingsSignOutConfirmTitle.string,
                isPresented: $confirmSignOut
            ) {
                Button(L10n.commonCancel.key, role: .cancel) {}
                Button(L10n.cloudSignOut.key, role: .destructive) {
                    onSignOutCloud()
                }
            } message: {
                Text(L10n.settingsSignOutConfirmMessage.string)
            }
            .task(id: account.map { ObjectIdentifier($0) }) {
                await account?.loadOverview()
            }
        }
    }

    // MARK: - Account

    @ViewBuilder
    private var accountSection: some View {
        if isStandalone {
            Section {
                accountSectionRows
            }
        } else {
            Section(L10n.settingsAccountGroup.key) {
                accountSectionRows
            }
        }
    }

    @ViewBuilder
    private var accountSectionRows: some View {
        if cloud != nil {
            LabeledContent(L10n.settingsStatusAccount.key) {
                Text(verbatim: accountEmail ?? L10n.cloudSignedOut.string)
                    .foregroundStyle(accountEmail == nil ? .secondary : .primary)
                    .accessibilityIdentifier("settings.cloudAccount")
            }
        }
        NavigationLink {
            SettingsServiceView(serviceSelection: serviceSelection)
        } label: {
            LabeledContent(L10n.settingsServiceModeRow.key) {
                Text(serviceSelection.activeLabel)
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityIdentifier("settings.serviceMode")
        if let statusError = account?.statusError {
            Text(L10nKey.errorKey(for: statusError).key)
                .font(.footnote)
                .foregroundStyle(.red)
                .accessibilityIdentifier("settings.account.statusError")
        }
        if cloud?.logoutPending == true {
            Text(L10n.cloudSignOutPending.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
    }

    // MARK: - Computers

    @ViewBuilder
    private var computersSection: some View {
        Section {
            if let appState, !appState.hosts.isEmpty {
                ForEach(appState.hosts) { host in
                    Button {
                        Task {
                            defaultHostErrorKey = nil
                            if let code = await appState.selectDefaultHost(host.hostId) {
                                defaultHostErrorKey = L10nKey.errorKey(for: code)
                            }
                        }
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: "desktopcomputer")
                                .foregroundStyle(.secondary)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(verbatim: host.displayName)
                                    .foregroundStyle(.primary)
                                Text(appState.hostStatus(
                                    for: host.hostId,
                                    fallbackOnline: host.online
                                ).presenceKey.key)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            }
                            Spacer()
                            if appState.shell?.defaultHost == host.hostId {
                                Image(systemName: "checkmark")
                                    .fontWeight(.semibold)
                                    .foregroundStyle(.tint)
                            }
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("settings.host.\(host.hostId)")
                }
            if let defaultHostErrorKey {
                Text(defaultHostErrorKey.key)
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .accessibilityIdentifier("settings.defaultHostError")
            }
            } else {
                Text(L10n.settingsComputersEmpty.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.computers.empty")
            }
            if isStandalone {
                NavigationLink {
                    SettingsStandaloneHostsView(
                        model: standaloneHosts,
                        onAddComputer: {
                            dismiss()
                            Task {
                                try? await Task.sleep(for: .milliseconds(300))
                                onAddHost?()
                            }
                        }
                    )
                } label: {
                    HStack(spacing: 10) {
                        Image(systemName: "server.rack")
                            .foregroundStyle(.tint)
                        Text(L10n.settingsStandaloneHostsTitle.key)
                            .foregroundStyle(.primary)
                    }
                }
                .accessibilityIdentifier("settings.addHost")
            }
        } header: {
            Text(L10n.settingsConnectedComputers.key)
        } footer: {
            Text(
                (isStandalone
                    ? L10nKey.settingsConnectedComputersFooter
                    : L10nKey.settingsConnectedComputersCloudFooter).key
            )
        }
    }

    // MARK: - Preferences

    private var preferencesSection: some View {
        Section {
            Toggle(
                L10n.settingsReasoning.key,
                isOn: Binding(
                    get: { reasoningVisible },
                    set: { visible in
                        reasoningErrorKey = setReasoningVisible(visible).map { $0.errorKey }
                    }
                )
            )
            .accessibilityIdentifier("settings.reasoning")
            if let reasoningErrorKey {
                Text(reasoningErrorKey.key).font(.footnote).foregroundStyle(.red)
            }
            Toggle(L10n.settingsWrapCodeLines.key, isOn: $wrapCodeLines)
                .accessibilityIdentifier("settings.wrapCodeLines")
            Picker(
                L10n.settingsRunningDelivery.key,
                selection: Binding(
                    get: { defaultRunningDelivery },
                    set: { choice in
                        deliveryErrorKey = setDefaultRunningDelivery(choice).map { $0.errorKey }
                    }
                )
            ) {
                Text(L10n.settingsRunningDeliveryQueue.key).tag(AppDeliveryChoice.queue)
                Text(L10n.settingsRunningDeliverySteer.key).tag(AppDeliveryChoice.steer)
            }
            .pickerStyle(.menu)
            .accessibilityIdentifier("settings.runningDelivery")
            if let deliveryErrorKey {
                Text(deliveryErrorKey.key).font(.footnote).foregroundStyle(.red)
            }
            if let notifications {
                NavigationLink {
                    NotificationSettingsDestination(model: notifications)
                } label: {
                    Label(L10n.settingsNotificationsTitle.key, systemImage: "bell")
                }
                .accessibilityIdentifier("settings.notifications")
            }
        } header: {
            Text(L10n.settingsGroupPreferences.key)
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                Text(L10n.settingsReasoningNote.key)
                Text(L10n.settingsWrapCodeLinesNote.key)
                Text(L10n.settingsRunningDeliveryNote.key)
            }
        }
    }

    // MARK: - Support & About

    private var supportSection: some View {
        Section(L10n.settingsSupportGroup.key) {
            NavigationLink {
                SettingsSupportView(diagnostics: diagnostics, settings: settings)
            } label: {
                Label(L10n.settingsSupportTitle.key, systemImage: "stethoscope")
            }
            .accessibilityIdentifier("settings.support")
            // Forget/revoke are Standalone device-trust actions. Cloud
            // computers are managed from the account and the directory.
            if isStandalone {
                NavigationLink {
                    SettingsDeviceManagementView(settings: settings)
                } label: {
                    Label(L10n.settingsDeviceManagement.key, systemImage: "laptopcomputer.and.iphone")
                }
                .accessibilityIdentifier("settings.deviceManagement")
            }
            LabeledContent(L10n.settingsAppVersion.key) {
                Text(verbatim: settings.appVersion)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.appVersion")
            }
            #if ENABLE_DEV_TOOLS
            Button(action: onDeveloperTools) {
                HStack {
                    Label(L10n.settingsDeveloper.key, systemImage: "hammer")
                    Spacer()
                    Text(verbatim: BuildInfo.current.displayLabel)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .accessibilityIdentifier("settings.developer")
            #endif
        }
    }
}
