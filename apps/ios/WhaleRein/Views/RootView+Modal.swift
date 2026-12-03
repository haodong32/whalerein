import SwiftUI

extension RootView {
    func canPresentRootSheet(_ route: AppRoute) -> Bool {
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
            runtime.router.dismiss()
        }
    }

    func handleModalDismissal() {
        #if DEBUG
        let opensDeveloperTools = opensDeveloperToolsAfterSettings
        opensDeveloperToolsAfterSettings = false
        Task {
            await runtime.completePendingScenario()
            await runtime.completePendingFixtureExit()
            if opensDeveloperTools {
                runtime.router.showsDeveloperTools = true
            }
        }
        #endif
    }
}
