// Inputs and intents the client-service selector needs.

import Foundation

/// Intents the selector needs from the shell.
struct ServiceSelectionActions {
    var switchToService: (AppServiceOption) async -> AppErrorCode?
    var enableLocal: (String) async -> AppErrorCode?
    var removeLocalCA: () async -> AppErrorCode?
    var importStandaloneCA: (String) async -> AppErrorCode?
    var removeStandaloneCA: () async -> AppErrorCode?
}

/// Everything the selector needs, bundled so screens can forward it.
struct ServiceSelectionContext {
    let configuration: AppConfigurationStore?
    let activeInstance: AppInstance?
    let actions: ServiceSelectionActions
    var retryConfiguration: (() async -> Bool)? = nil
    var isFixture = false
    var exitFixture: (() async -> Void)? = nil
}

@MainActor
extension ServiceSelectionContext {
        var activeLabel: String {
            let id = activeInstance?.id ?? configuration?.configuration.activeInstanceID ?? ""
            return options.first(where: { $0.id == id })?.titleKey.string ?? id
        }

        var options: [AppServiceOption] {
            guard let configuration = configuration else { return [] }
            return AppConfigurationStore.serviceOptions(
                for: configuration.instances,
                showsStaging: AppConfigurationStore.defaultShowsStaging,
                showsLocal: AppConfigurationStore.defaultShowsLocal
            )
        }

        var local: AppInstance? {
            configuration?.instances.first(where: { $0.isLocal })
        }

        /// Local can be created only together with its imported mkcert root.
        func needsLocalImport(_ option: AppServiceOption) -> Bool {
            option.kind == .createLocal && !(local?.hasCloudCA ?? false)
        }

        var standalone: AppInstance? {
            configuration?.instances.first(where: { $0.isStandalone })
        }
}

@MainActor
extension AppRuntime {
    var serviceSelectionContext: ServiceSelectionContext {
        let app = legacy
        let generation = app.activationGeneration
        #if DEBUG
        let exitFixture: (() async -> Void)? = {
            await self.exitFixture(for: app, generation: generation, openDeveloperTools: true)
        }
        #else
        let exitFixture: (() async -> Void)? = nil
        #endif
        return ServiceSelectionContext(
            configuration: app.configuration,
            activeInstance: app.activeInstance,
            actions: ServiceSelectionActions(
                switchToService: { option in
                    await self.performServiceAction(for: app, generation: generation) { await app.switchToService(option) }
                },
                enableLocal: { pem in
                    await self.performServiceAction(for: app, generation: generation) { await app.enableLocal(pem: pem) }
                },
                removeLocalCA: {
                    await self.performServiceAction(for: app, generation: generation) { await app.removeLocalCA() }
                },
                importStandaloneCA: { pem in
                    await self.performServiceAction(for: app, generation: generation) { await app.importStandaloneCA(pem) }
                },
                removeStandaloneCA: {
                    await self.performServiceAction(for: app, generation: generation) { await app.removeStandaloneCA() }
                }
            ),
            retryConfiguration: { await self.retryConfiguration(for: app, generation: generation) },
            isFixture: environment.usesFixtures,
            exitFixture: exitFixture
        )
    }
}
