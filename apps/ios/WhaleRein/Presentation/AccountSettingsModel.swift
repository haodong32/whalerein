// Settings account presentation: typed instance status, the Core-backed
// default computer and overview generations. Cloud app sign-in management and
// sign-out live in `CloudSignInModel`.

import Foundation
import WhaleReinMobile
import Observation

@MainActor
@Observable
final class AccountSettingsModel {
    private(set) var state = AccountState()

    private(set) var hosts: [HostRow] = []

    var status: InstanceStatus? { state.status.value }
    var statusError: AppErrorCode? { state.status.error }
    var defaultHostId: String? { state.defaultHostId }
    var defaultHostError: AppErrorCode? { state.defaultHostError }
    var statusKey: L10nKey? { state.statusKey }

    private let bridge: AppStateBridge?
    private let statusService: (any InstanceStatusService)?
    private var overviewGeneration: UInt64 = 0
    private var defaultHostSelectionGeneration: UInt64 = 0

    init(bridge: AppStateBridge?) {
        self.bridge = bridge
        self.statusService = bridge
    }

    /// Test seam: supply a typed status double without a live Core bridge.
    init(
        bridge: AppStateBridge?,
        statusService: (any InstanceStatusService)?
    ) {
        self.bridge = bridge
        self.statusService = statusService
    }

    // MARK: - Load

    /// Loads typed status first so unavailable/offline sections render even when
    /// the Host listing fails independently.
    ///
    /// `instanceStatus()` performs the single authoritative shell read; the Host
    /// list is then projected from that same snapshot instead of issuing a
    /// second `/v1/hosts` round trip through another `RefreshShell`.
    func loadOverview() async {
        overviewGeneration &+= 1
        let generation = overviewGeneration
        state.statusKey = nil
        await loadStatus(generation: generation)
        guard generation == overviewGeneration else { return }
        await loadHosts(generation: generation, refreshing: false)
    }

    func loadStatus() async {
        overviewGeneration &+= 1
        await loadStatus(generation: overviewGeneration)
    }

    private func loadStatus(generation: UInt64) async {
        guard let statusService else {
            guard generation == overviewGeneration else { return }
            state = AccountReduce.reduce(state, .statusFailed(.unavailable))
            return
        }
        guard generation == overviewGeneration else { return }
        state = AccountReduce.reduce(state, .statusLoadStarted)
        do {
            let loaded = try await statusService.instanceStatus()
            guard generation == overviewGeneration else { return }
            state = AccountReduce.reduce(state, .statusLoaded(loaded))
        } catch {
            guard generation == overviewGeneration else { return }
            state = AccountReduce.reduce(state, .statusFailed(Self.code(for: error)))
        }
    }

    func loadHosts() async {
        overviewGeneration &+= 1
        await loadHosts(generation: overviewGeneration, refreshing: true)
    }

    private func loadHosts(generation: UInt64, refreshing: Bool) async {
        guard generation == overviewGeneration else { return }
        guard let status else { return }
        guard status.accountState != .signedOut,
              status.deviceAccess != .signInRequired,
              status.deviceAccess != .unpaired else {
            guard generation == overviewGeneration else { return }
            hosts = []
            return
        }
        guard let bridge else {
            guard generation == overviewGeneration else { return }
            hosts = []
            state = AccountReduce.reduce(state, .defaultHostFailed(.integrationUnavailable))
            return
        }
        do {
            if refreshing {
                try await bridge.dispatch(.refreshShell)
            }
            guard generation == overviewGeneration else { return }
            hosts = bridge.shell?.hosts ?? []
            state = AccountReduce.reduce(state, .defaultHostSucceeded)
        } catch {
            guard generation == overviewGeneration else { return }
            hosts = []
            let code = error.appErrorCode
            if code != .notPaired {
                state = AccountReduce.reduce(state, .defaultHostFailed(code))
            }
        }
    }

    // MARK: - Default computer

    func selectDefaultHost(_ hostId: String) async {
        guard let statusService else { return }
        defaultHostSelectionGeneration &+= 1
        let generation = defaultHostSelectionGeneration
        let previousDefaultHostId = state.defaultHostId
        state = AccountReduce.reduce(state, .message(nil))
        state = AccountReduce.reduce(state, .defaultHostSelected(hostId))
        do {
            try await statusService.selectDefaultHost(hostId: hostId)
            guard generation == defaultHostSelectionGeneration else { return }
            state = AccountReduce.reduce(state, .defaultHostSelected(hostId))
            state = AccountReduce.reduce(state, .message(.settingsDefaultSaved))
            await loadStatus()
        } catch {
            guard generation == defaultHostSelectionGeneration else { return }
            state.defaultHostId = previousDefaultHostId
            state = AccountReduce.reduce(state, .defaultHostFailed(Self.code(for: error)))
        }
    }

    private static func code(for error: Error) -> AppErrorCode {
        (error as? SessionServiceError)?.code ?? .internalError
    }
}

// MARK: - Screen state (platform UI flow)

struct AccountState: Equatable, Sendable {
    var status: Load<InstanceStatus> = .idle
    var defaultHostId: String?
    var defaultHostError: AppErrorCode?
    var statusKey: L10nKey?
}

enum AccountEvent: Equatable, Sendable {
    case statusLoadStarted
    case statusLoaded(InstanceStatus)
    case statusFailed(AppErrorCode)
    case defaultHostSelected(String)
    case defaultHostSucceeded
    case defaultHostFailed(AppErrorCode)
    case message(L10nKey?)
}

enum AccountReduce {
    static func reduce(_ state: AccountState, _ event: AccountEvent) -> AccountState {
        var state = state
        switch event {
        case .statusLoadStarted:
            if !state.status.isLoaded { state.status = .loading }

        case .statusLoaded(let status):
            state.status = .loaded(status)
            if let defaultHost = status.defaultHost {
                state.defaultHostId = defaultHost
            }

        case .statusFailed(let code):
            state.status = .failed(code)

        case .defaultHostSelected(let hostId):
            state.defaultHostId = hostId
            state.defaultHostError = nil

        case .defaultHostSucceeded:
            state.defaultHostError = nil

        case .defaultHostFailed(let code):
            state.defaultHostError = code

        case .message(let key):
            state.statusKey = key
        }
        return state
    }
}
