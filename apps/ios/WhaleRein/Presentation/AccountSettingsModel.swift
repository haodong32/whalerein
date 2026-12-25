// Settings account presentation: Core's shell status projection, the
// Core-backed default computer and overview generations. Cloud app sign-in
// management and sign-out live in `CloudSignInModel`.

import Foundation
import WhaleReinMobile
import Observation

@MainActor
@Observable
final class AccountSettingsModel {
    private(set) var state = AccountState()

    private(set) var hosts: [HostRow] = []

    /// Core's last published shell snapshot: the single source of the typed
    /// service/account/device status this screen reads.
    var shell: ShellSnapshot? { state.status.value }
    var statusError: ErrorCode? { state.status.error }
    var defaultHostId: String? { state.defaultHostId }
    var defaultHostError: ErrorCode? { state.defaultHostError }
    var statusKey: L10nKey? { state.statusKey }

    private let bridge: AppStateBridge?
    private var overviewGeneration: UInt64 = 0
    private var defaultHostSelectionGeneration: UInt64 = 0

    init(bridge: AppStateBridge?) {
        self.bridge = bridge
    }

    // MARK: - Load

    /// Loads the shell status first so unavailable/offline sections render even
    /// when the Host listing fails independently.
    ///
    /// `loadStatus` performs the single authoritative shell read; the Host list
    /// is then projected from that same snapshot instead of issuing a second
    /// `/v1/hosts` round trip.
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
        guard let bridge else {
            guard generation == overviewGeneration else { return }
            state = AccountReduce.reduce(state, .statusFailed(.unavailable))
            return
        }
        guard generation == overviewGeneration else { return }
        state = AccountReduce.reduce(state, .statusLoadStarted)
        do {
            try await bridge.dispatch(.refreshShell)
            bridge.refresh(.shell)
            guard generation == overviewGeneration else { return }
            guard let shell = bridge.shell else {
                state = AccountReduce.reduce(state, .statusFailed(.unavailable))
                return
            }
            state = AccountReduce.reduce(state, .statusLoaded(shell))
        } catch {
            guard generation == overviewGeneration else { return }
            state = AccountReduce.reduce(state, .statusFailed(error.coreErrorCode))
        }
    }

    func loadHosts() async {
        overviewGeneration &+= 1
        await loadHosts(generation: overviewGeneration, refreshing: true)
    }

    private func loadHosts(generation: UInt64, refreshing: Bool) async {
        guard generation == overviewGeneration else { return }
        guard let shell else { return }
        guard shell.accountPhase != .signedOut,
              shell.deviceAccessState != .signInRequired,
              shell.deviceAccessState != .unpaired else {
            guard generation == overviewGeneration else { return }
            hosts = []
            return
        }
        guard let bridge else {
            guard generation == overviewGeneration else { return }
            hosts = []
            state = AccountReduce.reduce(state, .defaultHostFailed(.unavailable))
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
            let code = error.coreErrorCode
            if code != .notPaired {
                state = AccountReduce.reduce(state, .defaultHostFailed(code))
            }
        }
    }

    // MARK: - Default computer

    func selectDefaultHost(_ hostId: String) async {
        guard let bridge else { return }
        defaultHostSelectionGeneration &+= 1
        let generation = defaultHostSelectionGeneration
        let previousDefaultHostId = state.defaultHostId
        state = AccountReduce.reduce(state, .message(nil))
        state = AccountReduce.reduce(state, .defaultHostSelected(hostId))
        if let code = await bridge.selectDefaultHost(hostId) {
            guard generation == defaultHostSelectionGeneration else { return }
            state.defaultHostId = previousDefaultHostId
            state = AccountReduce.reduce(state, .defaultHostFailed(code))
            return
        }
        guard generation == defaultHostSelectionGeneration else { return }
        state = AccountReduce.reduce(state, .defaultHostSelected(hostId))
        state = AccountReduce.reduce(state, .message(.settingsDefaultSaved))
        await loadStatus()
    }
}

// MARK: - Screen state (platform UI flow)

struct AccountState: Equatable, Sendable {
    var status: Load<ShellSnapshot> = .idle
    var defaultHostId: String?
    var defaultHostError: ErrorCode?
    var statusKey: L10nKey?
}

enum AccountEvent: Equatable, Sendable {
    case statusLoadStarted
    case statusLoaded(ShellSnapshot)
    case statusFailed(ErrorCode)
    case defaultHostSelected(String)
    case defaultHostSucceeded
    case defaultHostFailed(ErrorCode)
    case message(L10nKey?)
}

enum AccountReduce {
    static func reduce(_ state: AccountState, _ event: AccountEvent) -> AccountState {
        var state = state
        switch event {
        case .statusLoadStarted:
            if !state.status.isLoaded { state.status = .loading }

        case .statusLoaded(let shell):
            state.status = .loaded(shell)
            if let defaultHost = shell.defaultHost {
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
