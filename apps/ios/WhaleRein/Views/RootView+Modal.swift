import SwiftUI

extension RootView {
    func canPresentRootSheet(_ route: AppRoute) -> Bool {
        // Invitation pairing is a Standalone-only surface. This second guard
        // keeps any future route mutation from leaking it into Cloud mode.
        if route == .invitation, runtime.activeInstance?.isStandalone != true {
            return false
        }
        #if DEBUG
        guard !runtime.router.bootstrapToolsPresented else { return false }
        #endif
        return runtime.router.presented == route
    }

    func updateRootSheet(_ route: AppRoute, presented: Bool) {
        #if DEBUG
        guard !runtime.router.bootstrapToolsPresented else { return }
        #endif
        if !presented, runtime.router.presented == route {
            if route == .invitation {
                runtime.dismissInvitationSheet()
            } else {
                runtime.router.dismiss()
            }
        }
    }

    func handleModalDismissal() {
        #if DEBUG
        let opensDeveloperTools = opensDeveloperToolsAfterSettings
        opensDeveloperToolsAfterSettings = false
        if opensDeveloperTools {
            runtime.router.showsDeveloperTools = true
        }
        #endif
    }
}

/// Confirmation raised when a Standalone invitation link arrives while a Cloud
/// instance is active. The sheet is never presented before the user confirms
/// the switch.
struct StandalonePairingPromptModifier: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        // Read the observable flag in the modifier body so the alert appears
        // and disappears with it; the setter owns the pending-URL cleanup.
        let isPromptVisible = runtime.isStandalonePairingPromptVisible
        content.alert(
            L10nKey.cloudPairingLinkTitle.string,
            isPresented: Binding(
                get: { isPromptVisible },
                set: { runtime.setStandalonePairingPromptVisible($0) }
            )
        ) {
            Button(L10n.commonCancel.key, role: .cancel) {
                runtime.cancelStandalonePairingLink()
            }
            Button(L10n.cloudSwitchAndPair.key) {
                runtime.confirmStandalonePairingLink()
            }
        } message: {
            Text(L10n.cloudPairingLinkMessage.key)
        }
    }
}
