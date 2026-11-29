import SwiftUI

struct ServiceConfigurationFailureView: View {
    let retry: (() async -> Bool)?
    @State private var isRetrying = false
    @State private var retryFailed = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(L10n.errorConfiguration.key)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("service.configurationError")
            if let retry {
                Button(L10n.commonRetry.key) {
                    isRetrying = true
                    Task {
                        retryFailed = !(await retry())
                        isRetrying = false
                    }
                }
                .disabled(isRetrying)
                .accessibilityIdentifier("service.configurationRetry")
            }
            if retryFailed {
                Text(L10n.errorConfiguration.key).foregroundStyle(.red)
            }
        }
    }
}

#if DEBUG
struct FixtureServiceNotice: View {
    let context: ServiceSelectionContext

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(DeveloperText.fixture).foregroundStyle(.secondary)
            if let exit = context.exitFixture {
                Button(DeveloperText.switchEnvironment) { Task { await exit() } }
                    .accessibilityIdentifier("developer.fixture.switchEnvironment")
            }
        }
    }
}
#endif
