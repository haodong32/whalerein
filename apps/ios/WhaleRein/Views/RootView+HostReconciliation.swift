import SwiftUI

/// Re-runs the normal switcher reconciliation when an authoritative Host list
/// removes the active conversation's or selected Host's identity.
struct HostListReconciliationModifier: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        content.onChange(of: runtime.bridge?.hosts.map(\.hostId)) { _, hostIds in
            guard let hostIds, runtime.bridge?.hostsLoadStatus == .ready else { return }
            let activeHostRemoved = runtime.conversation.map {
                !hostIds.contains($0.hostId)
            } ?? false
            let selectedHostRemoved = runtime.selectedHostId.map {
                !hostIds.contains($0)
            } ?? false
            guard activeHostRemoved || selectedHostRemoved else { return }
            Task { await runtime.refreshSwitcher() }
        }
    }
}
