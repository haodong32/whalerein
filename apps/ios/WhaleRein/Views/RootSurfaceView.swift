// The single root surface for the current runtime state. `RootView` composes
// this switch with the root-level chrome; each landing state renders an existing
// budgeted surface, and the paired workbench lives in `RootSessionPaneView`.

import SwiftUI

struct RootSurfaceView: View {
    let runtime: AppRuntime
    var app: AppRuntime { runtime }

    @ViewBuilder
    var body: some View {
        switch app.rootContent {
        case .revoked:
            RevokedDeviceView(app: app)
        case .upgradeRequired:
            ConversationRootPlaceholderView(app: app)
        case .restoring:
            ProgressView(L10n.conversationRestoring.key)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .paired:
            RootSessionPaneView(runtime: runtime)
        case .cloudSignIn:
            if let cloud = app.cloudSignIn {
                CloudSignInRootView(
                    cloud: cloud,
                    serviceSelection: runtime.serviceSelectionContext,
                    appState: app.bridge
                ) {
                    app.openStandalonePairingFlow()
                } onOpenDeveloperTools: {
                    #if ENABLE_DEV_TOOLS
                    runtime.router.showsDeveloperTools = true
                    #endif
                }
            }
        case .keychainLocked:
            KeychainLockedView(app: app)
        case .unavailable(let code):
            ContentUnavailableView {
                Label(
                    app.activeInstance?.service == .cloud ? L10n.cloudWelcomeTitle.key : L10n.appName.key,
                    systemImage: app.activeInstance?.service == .cloud ? "icloud.slash" : "exclamationmark.triangle"
                )
            } description: {
                Text(code.errorKey.key)
            } actions: {
                Button(L10n.commonRetry.key) {
                    Task { _ = await app.retryConfiguration() }
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("cloud.retry")
            }
            .accessibilityIdentifier("cloud.unavailable")
        case .standalonePairing:
            StandalonePairingRootView(runtime: runtime)
        }
    }
}
