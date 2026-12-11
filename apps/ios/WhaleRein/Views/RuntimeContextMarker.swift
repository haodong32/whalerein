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
