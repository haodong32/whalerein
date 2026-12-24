// Runtime context passed to sheets without any bottom debug overlay.

import SwiftUI

struct RuntimeDisplayContext {
    var environment: AppCloudEnvironment?
    var isFixture = false
    var hidesDeveloperStatus = false
}

private struct RuntimeDisplayContextKey: EnvironmentKey {
    static let defaultValue = RuntimeDisplayContext()
}

extension EnvironmentValues {
    var runtimeDisplayContext: RuntimeDisplayContext {
        get { self[RuntimeDisplayContextKey.self] }
        set { self[RuntimeDisplayContextKey.self] = newValue }
    }
}

struct RuntimeContextMarker: ViewModifier {
    let environment: AppCloudEnvironment?
    let isFixture: Bool
    var hidesDeveloperStatus: Bool? = nil

    func body(content: Content) -> some View {
        content.environment(\.runtimeDisplayContext, RuntimeDisplayContext(
            environment: environment,
            isFixture: isFixture,
            hidesDeveloperStatus: hidesDeveloperStatus ?? false
        ))
    }
}

extension RuntimeContextMarker {
    /// Marker for a sheet opened from the runtime: the active instance's
    /// environment plus the developer-status toggle (product builds always
    /// report developer status as visible to the sheet).
    @MainActor
    init(runtime: AppRuntime) {
        #if ENABLE_DEV_TOOLS
        let hidesDeveloperStatus = runtime.hidesDeveloperStatus
        #else
        let hidesDeveloperStatus = false
        #endif
        self.init(
            environment: runtime.activeInstance?.environment,
            isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: hidesDeveloperStatus
        )
    }
}
