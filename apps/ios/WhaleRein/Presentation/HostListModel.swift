// Host list presentation state: authorized Hosts, online state and the
// remembered selection. Every read is a `RefreshShell` intent on the shared
// Rust controller; the shell snapshot is the only source.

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

    /// One business state for the switcher lists; this model owns the Host part.
    private(set) var state = SessionsState()

    var hosts: [HostSummary] { lastHosts ?? state.hosts.value ?? [] }
    var selectedHostId: String? { state.selectedHostId }
    var loadState: LoadState {
        if let failure = lastFailure { return .failed(failure) }
        if isLoading { return .loading }
        return lastHosts == nil ? .idle : .loaded
    }
    var errorKey: L10nKey? {
        lastFailure.map { L10nKey.errorKey(for: $0) }
    }

    private let service: any SessionService
    private let preferences: PreferencesStore
    private var appState: AppStateBridge?
    private var snapshotObserver: UUID?
    private var lastHosts: [HostSummary]?
    private var lastFailure: AppErrorCode?
    private var isLoading = false
    private var cacheGeneration: UInt64 = 0

    init(service: any SessionService, preferences: PreferencesStore) {
        self.service = service
        self.preferences = preferences
        state.selectedHostId = preferences.value.lastHostId
    }

    func load() async {
        guard !isLoading else { return }
        let generation = cacheGeneration
        isLoading = true
        defer { isLoading = false }
        if let fallback = service as? any SessionInventoryFallback {
            do {
                let hosts = try await fallback.hosts()
                guard generation == cacheGeneration else { return }
                lastHosts = hosts
                lastFailure = nil
            } catch {
                guard generation == cacheGeneration else { return }
                lastFailure = Self.code(for: error)
            }
            return
        }
        guard let bridge = ensureBridge() else {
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
                lastFailure = Self.code(for: error)
            }
        }
    }

    func select(_ hostId: String) {
        guard hosts.contains(where: { $0.hostId == hostId }) else { return }
        state.selectedHostId = hostId
        preferences.update { $0.lastHostId = hostId }
    }

    func host(_ hostId: String) -> HostSummary? {
        hosts.first { $0.hostId == hostId }
    }

    func reset() {
        state = SessionsReduce.reduce(state, .reset)
        lastHosts = nil
        lastFailure = nil
        cacheGeneration &+= 1
    }

    private func ensureBridge() -> AppStateBridge? {
        if let appState { return appState }
        guard let provider = service as? any AppStateProviding,
              let bridge = provider.appStateBridge(hostId: "", sessionId: "") else { return nil }
        appState = bridge
        apply(bridge.shell)
        snapshotObserver = bridge.addSnapshotObserver { [weak self] snapshot in
            guard case let .shell(shell) = snapshot else { return }
            self?.apply(shell)
        }
        return bridge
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
            agentCount: row.agentCount,
            connectedClients: nil,
            summaryObservedAtUnixMs: nil,
            summaryStale: row.summaryStale,
            connectionState: row.connectionState
        )
    }

    private static func code(for error: Error) -> AppErrorCode {
        error.appErrorCode
    }
}
