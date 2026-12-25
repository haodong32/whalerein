// Inputs and intents the client-service selector needs.

import Foundation
import WhaleReinMobile

/// Intents the selector needs from the shell.
struct ServiceSelectionActions {
    var switchToService: (AppServiceOption) async -> BootstrapError?
    var enableLocal: (String) async -> BootstrapError?
    var removeLocalCA: () async -> BootstrapError?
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

        /// Local uses a publicly trusted `*.local.whalerein.com` certificate by
        /// default; importing a custom CA is optional.
        func needsLocalImport(_ option: AppServiceOption) -> Bool {
            false
        }
}
