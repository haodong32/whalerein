// Settings preview backed by a deterministic Core scenario bridge.

import SwiftUI

#if DEBUG
#Preview("Settings fixture") {
    let directory = ScenarioBuilder.temporaryDirectory()
    let bridge = try? AppStateBridge.scenario("conversation.idle-ready")
    SettingsView(
        settings: SettingsModel(
            bridge: bridge,
            appVersion: "0.1.0",
            dataDirectory: directory,
            isStaging: false,
            isFixtureBacked: true,
            onDeviceReset: {}
        ),
        diagnostics: DiagnosticsModel(
            bridge: bridge,
            appVersion: "0.1.0",
            stagingDirectory: directory
        ),
        account: nil,
        operations: bridge,
        cloud: nil,
        serviceSelection: ServiceSelectionContext(
            configuration: nil,
            activeInstance: nil,
            actions: ServiceSelectionActions(
                switchToService: { _ in nil },
                enableLocal: { _ in nil },
                removeLocalCA: { nil },
                importStandaloneCA: { _ in nil },
                removeStandaloneCA: { nil }
            )
        ),
        appState: bridge,
        reasoningVisible: false,
        defaultRunningDelivery: .queue,
        setReasoningVisible: { _ in nil },
        setDefaultRunningDelivery: { _ in nil },
        onSignOutCloud: {},
        onAddHost: {}
    )
}
#endif
