// Navigation state only. Routes never hold business state or a service handle;
// a screen derives what it shows from its own feature state.

import Foundation
import Observation

enum AppRoute: Equatable, Sendable {
    case settings
    case diagnostics
    case invitation
    case serviceSelection
    case conversation
}

@MainActor
@Observable
final class AppRouter {
    /// The route presented as a sheet over the current root, if any.
    var presented: AppRoute?
    /// Root the app is currently showing.
    private(set) var root: AppRoute = .conversation
    #if ENABLE_DEV_TOOLS
    /// Developer-tools presentation. Compiled only for dev/preview builds.
    var showsDeveloperTools = false
    var bootstrapToolsPresented = false
    #endif

    func present(_ route: AppRoute) {
        presented = route
    }

    func dismiss() {
        presented = nil
    }

}
