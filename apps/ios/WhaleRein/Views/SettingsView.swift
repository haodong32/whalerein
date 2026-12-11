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
                readingGroup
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
                get: { diagnostics.shareFile },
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
        }
    }
    private var accountGroup: some View {
        Section(L10n.settingsAccountGroup.key) {
            LabeledContent {
                Text(verbatim: accountEmail ?? L10n.cloudSignedOut.string)
                    .foregroundStyle(accountEmail == nil ? .secondary : .primary)
                    .accessibilityIdentifier("settings.cloudAccount")
            } label: {
                Text(accountEmail ?? L10n.settingsStatusAccount.string)
            }
            LabeledContent(L10n.settingsAccountEnvironment.key) {
                Text(verbatim: environmentLabel)
                    .foregroundStyle(.secondary)
            }
            if cloud?.logoutPending == true {
                Text(L10n.cloudSignOutPending.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            ServiceSelectionView(showsStandaloneCA: true, context: serviceSelection)
            if let appState, !appState.hosts.isEmpty {
                Text(L10n.settingsConnectedComputers.key)
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(.secondary)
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
                                Text(L10n.settingsDefaultCurrent.key)
                                    .font(.caption)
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
    private var readingGroup: some View {
        Section {
            Toggle(
                L10n.settingsReasoning.key,
                isOn: Binding(
                    get: { reasoningVisible },
                    set: { visible in
                        if let code = setReasoningVisible(visible) {
                            reasoningErrorKey = L10nKey.errorKey(for: code)
                        } else {
                            reasoningErrorKey = nil
                        }
                    }
                )
            )
            .accessibilityIdentifier("settings.reasoning")
            Text(L10n.settingsReasoningNote.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
            if let reasoningErrorKey {
                Text(reasoningErrorKey.key).font(.footnote).foregroundStyle(.red)
            }
            Picker(
                L10n.settingsRunningDelivery.key,
                selection: Binding(
                    get: { defaultRunningDelivery },
                    set: { choice in
                        if let code = setDefaultRunningDelivery(choice) {
                            deliveryErrorKey = L10nKey.errorKey(for: code)
                        } else {
                            deliveryErrorKey = nil
                        }
                    }
                )
            ) {
                Text(L10n.settingsRunningDeliveryQueue.key).tag(AppDeliveryChoice.queue)
                Text(L10n.settingsRunningDeliverySteer.key).tag(AppDeliveryChoice.steer)
            }
            .pickerStyle(.segmented)
            .accessibilityIdentifier("settings.runningDelivery")
            Text(L10n.settingsRunningDeliveryNote.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
            if let deliveryErrorKey {
                Text(deliveryErrorKey.key).font(.footnote).foregroundStyle(.red)
            }
        } header: {
            Text(L10n.settingsReadingGroup.key)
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
                    Text("DEBUG").font(.caption.weight(.semibold))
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
    private var environmentLabel: String {
        guard let instance = serviceSelection.activeInstance else {
            return L10n.settingsStatusUnavailable.string
        }
        switch instance.environment {
        case .production: return "Production"
        case .staging: return "Staging"
        case .local: return "Local"
        case nil: return L10n.serviceStandalone.string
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