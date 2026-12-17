// Four native settings groups: account, reading, support, and security.

import SwiftUI
import WhaleReinMobile

struct SettingsView: View {
    let settings: SettingsModel
    let diagnostics: DiagnosticsModel
    let account: AccountSettingsModel?
    let operations: AppStateBridge?
    let cloud: CloudSignInModel?
    let serviceSelection: ServiceSelectionContext
    let appState: AppStateBridge?
    let reasoningVisible: Bool
    let defaultRunningDelivery: AppDeliveryChoice
    let setReasoningVisible: (Bool) -> AppErrorCode?
    let setDefaultRunningDelivery: (AppDeliveryChoice) -> AppErrorCode?
    let onSignOutCloud: () -> Void
    let onAddHost: () -> Void
    var onDeveloperTools: () -> Void = {}

    @Environment(\.dismiss) private var dismiss
    @Environment(\.runtimeDisplayContext) private var runtimeDisplayContext
    @State private var reasoningErrorKey: L10nKey?
    @State private var deliveryErrorKey: L10nKey?
    @State private var showDiagnostics = false

    private var pendingAction: SettingsAction? { settings.state.pendingConfirmation }
    private var accountEmail: String? { cloud?.account?.email }

    var body: some View {
        NavigationStack {
            Form {
                accountGroup
                appSessionsGroup
                computersGroup
                reasoningGroup
                deliveryGroup
                supportGroup
                securityGroup
            }
            .navigationTitle(L10n.settingsTitle.key)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("settings.done")
                }
            }
            .sheet(isPresented: $showDiagnostics) {
                DiagnosticsView(model: diagnostics)
                    .modifier(runtimeMarker)
                    .privacyShieldFromEnvironment()
            }
            .sheet(item: Binding(
                get: { showDiagnostics ? nil : diagnostics.shareFile },
                set: { if $0 == nil { diagnostics.dismissShare() } }
            )) { file in
                ShareSheet(url: file.url) { diagnostics.shareCompleted(completed: $0) }
            }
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
            .task(id: account.map { ObjectIdentifier($0) }) {
                await account?.load()
            }
        }
    }

    @ViewBuilder
    private var appSessionsGroup: some View {
        if let account, account.showsAppSessions {
            SettingsAppSessionsSection(model: account)
        }
    }

    private var accountGroup: some View {
        Section(L10n.settingsAccountGroup.key) {
            LabeledContent(L10n.settingsStatusAccount.key) {
                Text(verbatim: accountEmail ?? L10n.cloudSignedOut.string)
                    .foregroundStyle(accountEmail == nil ? .secondary : .primary)
                    .accessibilityIdentifier("settings.cloudAccount")
            }
            LabeledContent(L10n.settingsAccountEnvironment.key) {
                Text(environmentLabel.key)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.account.environment")
            }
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
            ServiceSelectionView(showsStandaloneCA: true, context: serviceSelection)
        }
    }

    @ViewBuilder
    private var computersGroup: some View {
        Section(L10n.settingsConnectedComputers.key) {
            if let appState, !appState.hosts.isEmpty {
                ForEach(appState.hosts) { host in
                    Button {
                        Task { await appState.selectDefaultHost(host.hostId) }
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
            }
            Button {
                dismiss()
                Task {
                    try? await Task.sleep(for: .milliseconds(300))
                    onAddHost()
                }
            } label: {
                Label(L10n.settingsAddHost.key, systemImage: "plus.circle")
            }
            .accessibilityIdentifier("settings.addHost")
        }
    }

    private var reasoningGroup: some View {
        Section {
            Toggle(
                L10n.settingsReasoning.key,
                isOn: Binding(
                    get: { reasoningVisible },
                    set: { visible in
                        reasoningErrorKey = setReasoningVisible(visible).map { L10nKey.errorKey(for: $0) }
                    }
                )
            )
            .accessibilityIdentifier("settings.reasoning")
            if let reasoningErrorKey {
                Text(reasoningErrorKey.key).font(.footnote).foregroundStyle(.red)
            }
        } header: {
            Text(L10n.settingsReadingGroup.key)
        } footer: {
            Text(L10n.settingsReasoningNote.key)
        }
    }

    private var deliveryGroup: some View {
        Section {
            Picker(
                L10n.settingsRunningDelivery.key,
                selection: Binding(
                    get: { defaultRunningDelivery },
                    set: { choice in
                        deliveryErrorKey = setDefaultRunningDelivery(choice).map { L10nKey.errorKey(for: $0) }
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
        } footer: {
            Text(L10n.settingsRunningDeliveryNote.key)
        }
    }
    private var supportGroup: some View {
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
            LabeledContent(L10n.settingsAppVersion.key) {
                Text(verbatim: settings.appVersion)
                    .accessibilityIdentifier("settings.appVersion")
            }
            #if DEBUG
            Button(action: onDeveloperTools) {
                HStack {
                    Label(L10n.settingsDeveloper.key, systemImage: "hammer")
                    Spacer()
                    Text("DEBUG")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .accessibilityIdentifier("settings.developer")
            #endif
        }
    }
    private var securityGroup: some View {
        Section(L10n.settingsSecurityGroup.key) {
            if cloud?.account != nil {
                Button(role: .destructive, action: onSignOutCloud) {
                    Text(L10n.cloudSignOut.key)
                }
                .accessibilityIdentifier("settings.cloudSignOut")
                .disabled(settings.isBusy)
            }
            Button(role: .destructive) {
                settings.requestConfirmation(.forgetDevice)
            } label: {
                Text(L10n.settingsForget.key)
            }
            .disabled(settings.isBusy)
            .accessibilityIdentifier("settings.forget")
            Button(role: .destructive) {
                settings.requestConfirmation(.revokeDevice)
            } label: {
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
    private var environmentLabel: L10nKey {
        guard let instance = serviceSelection.activeInstance else {
            return .settingsStatusUnavailable
        }
        return L10nKey.settingsEnvironmentKey(for: instance.environment)
    }
    private var runtimeMarker: RuntimeContextMarker {
        RuntimeContextMarker(
            environment: runtimeDisplayContext.environment,
            isFixture: runtimeDisplayContext.isFixture,
            hidesDeveloperStatus: runtimeDisplayContext.hidesDeveloperStatus
        )
    }
}
