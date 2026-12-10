// Host list presentation state: authorized Hosts, online state and the
// remembered selection. Every read is a `refreshShell` intent on AppStateBridge.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class HostListModel {
    enum LoadState: Equatable {
        case idle
        case loading
        case loaded
        case failed(AppErrorCode)
    }

    private(set) var selectedHostId: String?

    var hosts: [HostSummary] { lastHosts ?? [] }
    var loadState: LoadState {
        if let failure = lastFailure { return .failed(failure) }
        if isLoading { return .loading }
        return lastHosts == nil ? .idle : .loaded
    }
    var errorKey: L10nKey? {
        lastFailure.map { L10nKey.errorKey(for: $0) }
    }

    private let bridge: AppStateBridge?
    private let preferences: PreferencesStore
    private var snapshotObserver: UUID?
    private var lastHosts: [HostSummary]?
    private var lastFailure: AppErrorCode?
    private var isLoading = false
    private var cacheGeneration: UInt64 = 0

    init(bridge: AppStateBridge?, preferences: PreferencesStore) {
        self.bridge = bridge
        self.preferences = preferences
        self.selectedHostId = preferences.value.lastHostId
        if let bridge {
            apply(bridge.shell)
            snapshotObserver = bridge.addSnapshotObserver { [weak self] snapshot in
                guard case let .shell(shell) = snapshot else { return }
                self?.apply(shell)
            }
        }
    }

    func load() async {
        guard !isLoading else { return }
        let generation = cacheGeneration
        isLoading = true
        defer { isLoading = false }
        guard let bridge else {
            lastFailure = .integrationUnavailable
            return
        }
        do {
            try await bridge.dispatch(.refreshShell)
            guard generation == cacheGeneration else { return }
            apply(bridge.shell)
            lastFailure = nil
        } catch {
            guard generation == cacheGeneration else { return }
            apply(bridge.shell)
            if lastHosts == nil {
                lastFailure = error.appErrorCode
            }
        }
    }

    func select(_ hostId: String) {
        guard hosts.contains(where: { $0.hostId == hostId }) else { return }
        selectedHostId = hostId
        preferences.update { $0.lastHostId = hostId }
    }

    func host(_ hostId: String) -> HostSummary? {
        hosts.first { $0.hostId == hostId }
    }

    func reset() {
        selectedHostId = nil
        lastHosts = nil
        lastFailure = nil
        cacheGeneration &+= 1
    }

    private func apply(_ shell: ShellSnapshot?) {
        guard let shell else { return }
        lastHosts = shell.hosts.map(Self.summary)
    }

    static func summary(from row: HostRow) -> HostSummary {
        HostSummary(
            hostId: row.hostId,
            online: row.online,
            fingerprint: "",
            protocolVersion: String(row.protocolVersion),
            displayName: row.displayName,
            agentCount: UInt64(row.agentCount),
            connectedClients: nil,
            summaryObservedAtUnixMs: nil,
            summaryStale: row.summaryStale,
            connectionState: row.connectionState
        )
    }
}
