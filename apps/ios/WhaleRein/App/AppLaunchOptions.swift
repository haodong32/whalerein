// Minimal launch-time presentation and environment options.

import Foundation

struct LaunchOptions: Sendable {
    var staging = false
    var largeText = false

    init(staging: Bool = false, largeText: Bool = false) {
        self.staging = staging
        self.largeText = largeText
    }

    init(arguments: [String]) {
        self.staging = arguments.contains("-staging")
            || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true
        self.largeText = false
    }
}
