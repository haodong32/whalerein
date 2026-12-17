// Settings previews backed by a deterministic Core scenario bridge.

import SwiftUI

#if DEBUG
@MainActor
private func previewServiceSelection() -> ServiceSelectionContext {
    ServiceSelectionContext(
        configuration: nil,
        activeInstance: nil,
        actions: ServiceSelectionActions(
            switchToService: { _ in nil },
            enableLocal: { _ in nil },
            removeLocalCA: { nil },
            importStandaloneCA: { _ in nil },
            removeStandaloneCA: { nil }
        )
    )
}

@MainActor
private func previewSettings(
    bridge: AppStateBridge?,
    directory: URL
) -> SettingsModel {
    SettingsModel(
        bridge: bridge,
        appVersion: "0.1.0",
        dataDirectory: directory,
        isStaging: false,
        isFixtureBacked: true,
        onDeviceReset: {}
    )
}

#Preview("Settings fixture") {
    let directory = ScenarioBuilder.temporaryDirectory()
    let bridge = try? AppStateBridge.scenario("conversation.idle-ready")
    SettingsView(
        settings: previewSettings(bridge: bridge, directory: directory),
        diagnostics: DiagnosticsModel(
            bridge: bridge,
            appVersion: "0.1.0",
            stagingDirectory: directory
        ),
        account: nil,
        operations: bridge,
        cloud: nil,
        serviceSelection: previewServiceSelection(),
        appState: bridge,
        reasoningVisible: false,
        defaultRunningDelivery: .queue,
        setReasoningVisible: { _ in nil },
        setDefaultRunningDelivery: { _ in nil },
        onSignOutCloud: {},
        onAddHost: {}
    )
}

#Preview("Settings standalone, no computers") {
    let directory = ScenarioBuilder.temporaryDirectory()
    let bridge = try? AppStateBridge.scenario("conversation.idle-ready")
    SettingsView(
        settings: previewSettings(bridge: bridge, directory: directory),
        diagnostics: DiagnosticsModel(
            bridge: bridge,
            appVersion: "0.1.0",
            stagingDirectory: directory
        ),
        account: nil,
        operations: nil,
        cloud: nil,
        serviceSelection: previewServiceSelection(),
        appState: nil,
        reasoningVisible: false,
        defaultRunningDelivery: .queue,
        setReasoningVisible: { _ in nil },
        setDefaultRunningDelivery: { _ in nil },
        onSignOutCloud: {},
        onAddHost: {}
    )
}
#endif
