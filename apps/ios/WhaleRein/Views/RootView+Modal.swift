import SwiftUI

extension RootView {
    func canPresentRootSheet(_ route: AppRoute) -> Bool {
        // Invitation pairing is a Standalone-only surface. This second guard
        // keeps any future route mutation from leaking it into Cloud mode.
        if route == .invitation, runtime.activeInstance?.isStandalone != true {
            return false
        }
        #if ENABLE_DEV_TOOLS
        guard !runtime.router.bootstrapToolsPresented else { return false }
        #endif
        return runtime.router.presented == route
    }

    func updateRootSheet(_ route: AppRoute, presented: Bool) {
        #if ENABLE_DEV_TOOLS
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
        #if ENABLE_DEV_TOOLS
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
        // Read the observable flags in the modifier body so alerts appear and
        // disappear with them; the setters own pending-URL and error cleanup.
        let isPromptVisible = runtime.isStandalonePairingPromptVisible
        let switchError = runtime.standaloneSwitchError
        content
            .alert(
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
            .alert(
                L10nKey.serviceSwitchFailedTitle.string,
                isPresented: Binding(
                    get: { switchError != nil },
                    set: { if !$0 { runtime.standaloneSwitchError = nil } }
                ),
                presenting: switchError
            ) { _ in
                Button(L10n.commonClose.key, role: .cancel) {
                    runtime.standaloneSwitchError = nil
                }
            } message: { error in
                Text(L10nKey.errorKey(for: error).key)
            }
    }
}
