// Main-actor network tier for the automatic attachment-download policy.
//
// Core owns the thresholds; the shell only reports whether the current path is
// constrained. An unsatisfied path is reported as constrained (conservative),
// and an expensive or Low Data Mode path counts as constrained too.

import Foundation
import Network
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class NetworkTierMonitor {
    static let shared = NetworkTierMonitor()

    private(set) var tier: NetworkTier = .unconstrained

    private let monitor: NWPathMonitor
    private let queue = DispatchQueue(label: "com.whalerein.ios.network-tier")

    init() {
        monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let constrained = path.status != .satisfied
                || path.isExpensive
                || path.isConstrained
            Task { @MainActor [weak self] in
                let next: NetworkTier = constrained ? .constrained : .unconstrained
                guard let self, self.tier != next else { return }
                self.tier = next
            }
        }
        monitor.start(queue: queue)
    }

    deinit {
        monitor.cancel()
    }
}
