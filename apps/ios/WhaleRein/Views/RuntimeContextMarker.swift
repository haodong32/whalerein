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
    @Environment(\.runtimeDisplayContext) private var currentContext
    let environment: AppCloudEnvironment?
    let isFixture: Bool
    var hidesDeveloperStatus: Bool? = nil

    @ViewBuilder
    func body(content: Content) -> some View {
        #if DEBUG
        let showsFixture = isFixture
        #else
        let showsFixture = false
        #endif
        #if DEBUG
        let hidesStatus = hidesDeveloperStatus ?? currentContext.hidesDeveloperStatus
        #else
        let hidesStatus = false
        #endif
        if !hidesStatus && (showsFixture || environment == .staging || environment == .local) {
            content
                .environment(\.runtimeDisplayContext, RuntimeDisplayContext(
                    environment: environment, isFixture: isFixture, hidesDeveloperStatus: hidesStatus
                ))
                .modifier(FloatingDeveloperOverlay(bottomInset: 24) {
                HStack(spacing: 8) {
                    #if DEBUG
                    Text("DEBUG").fontWeight(.bold)
                    #endif
                    if environment == .staging {
                        Text("Staging").accessibilityIdentifier("environment.staging.sheet")
                    } else if environment == .local {
                        Text("Local").accessibilityIdentifier("environment.local.sheet")
                    }
                    #if DEBUG
                    if showsFixture {
                        Text(DeveloperText.fixture).accessibilityIdentifier("developer.fixture.sheet")
                    }
                    #endif
                }
                .font(.caption.weight(.medium))
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.ultraThinMaterial, in: Capsule())
                .overlay(Capsule().strokeBorder(.primary.opacity(0.12)))
                .shadow(color: .black.opacity(0.12), radius: 8, y: 3)
            })
        } else {
            content.environment(\.runtimeDisplayContext, RuntimeDisplayContext(
                environment: environment, isFixture: isFixture, hidesDeveloperStatus: hidesStatus
            ))
        }
    }
}
