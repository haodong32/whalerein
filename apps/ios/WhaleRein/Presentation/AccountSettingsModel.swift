// Settings account and computer presentation: typed instance status, the
// Core-backed default computer, and scoped Cloud app sign-ins.
//
// The model never holds credentials. It asks Core for the locally retained
// current Cloud session identity so the listing can label this app, and it
// reuses the Cloud sign-in branch's `CloudAccountService` session methods for
// exactly scoped single or account-wide revocation with pending results.

import Foundation
import WhaleReinMobile
import Observation

enum AccountSessionScope: Equatable, Sendable {
    case one(String)
    case all
}

struct AccountAppSession: Identifiable, Equatable, Sendable {
    let sessionId: String
    let instanceId: String
    let expiresAt: UInt64
    var state: CloudAccountSessionState
    let isCurrent: Bool

    var id: String { sessionId }
    var isActive: Bool { state == .active }

    var stateKey: L10nKey {
        switch state {
        case .active: return .settingsAppSessionsActive
        case .pending: return .settingsAppSessionsPendingState
        case .revoked: return .settingsAppSessionsRevokedState
        }
    }
}

/// Authoritative result of a scoped revocation. `scope` is what the user asked
/// for; `state` is what Cloud/Core reported, so a pending account-wide result is
/// never presented as a confirmed single sign-out.
struct AccountSessionRevocation: Equatable, Sendable {
    let scope: AccountSessionScope
    let state: CloudAccountSessionState
    let affectedSessionIds: [String]

    var isPending: Bool { state == .pending }
}

/// What the Cloud app-session section should render. `.loading` also covers
/// the pre-load `.idle` state so the first paint never claims the list is empty
/// while the read is still pending.
enum AccountSessionsPresentation: Equatable, Sendable {
    case loading
    case empty
    case list([AccountAppSession])
    case failed(AppErrorCode)
}

@MainActor
@Observable
final class AccountSettingsModel {
    private(set) var state = AccountState()

    private(set) var hosts: [HostRow] = []

    var status: InstanceStatus? { state.status.value }
    var statusError: AppErrorCode? { state.status.error }
    var defaultHostId: String? { state.defaultHostId }
    var defaultHostError: AppErrorCode? { state.defaultHostError }
    var sessions: [AccountAppSession] { state.sessions.value ?? [] }
    var sessionsError: AppErrorCode? { state.sessions.error }
    var sessionsPresentation: AccountSessionsPresentation {
        switch state.sessions {
        case .idle, .loading:
            return .loading
        case .loaded(let sessions):
            return sessions.isEmpty ? .empty : .list(sessions)
        case .failed(let code):
            return .failed(code)
        }
    }
    var revokingScope: AccountSessionScope? {
        if case .revoking(let scope) = state.revocation { return scope }
        return nil
    }
    var lastRevocation: AccountSessionRevocation? {
        if case .settled(let result) = state.revocation { return result }
        return nil
    }
    var revocationError: AppErrorCode? {
        if case .failed(let code) = state.revocation { return code }
        return nil
    }
    var statusKey: L10nKey? { state.statusKey }

    private let bridge: AppStateBridge?
    private let statusService: (any InstanceStatusService)?
    private let cloud: (any CloudAccountService)?
    private var sessionsLoadGeneration: UInt64 = 0
    private var overviewGeneration: UInt64 = 0
    private var defaultHostSelectionGeneration: UInt64 = 0
    private var currentSessionId: String?
    private var lastLoadedSessions: [AccountAppSession] = []

    /// Called only when the current app session is affected (single current
    /// revocation or any account-wide revocation). The flag is true while the
    /// remote sign-out is only pending.
    var onSignedOut: ((Bool) -> Void)?

    init(bridge: AppStateBridge?) {
        self.bridge = bridge
        self.statusService = bridge
        self.cloud = bridge
    }

    /// Test seam: supply typed status/Cloud doubles without a live Core bridge.
    init(
        bridge: AppStateBridge?,
        statusService: (any InstanceStatusService)?,
        cloud: (any CloudAccountService)?
    ) {
        self.bridge = bridge
        self.statusService = statusService
        self.cloud = cloud
    }

    var isCloud: Bool { status?.service == .cloud }
    var isSignedIn: Bool { status?.accountState == .signedIn }
    /// Settings only shows the Cloud app-session section for a signed-in Cloud
    /// account; standalone and signed-out instances have no sessions to manage.
    var showsAppSessions: Bool { isCloud && isSignedIn }
    var isBusy: Bool { revokingScope != nil }

    // MARK: - Load

    /// Loads typed status first so unavailable/offline sections render even when
    /// the Host or account listing fails independently.
    func load() async {
        guard !isBusy else { return }
        overviewGeneration &+= 1
        sessionsLoadGeneration &+= 1
        let generation = overviewGeneration
        // A fresh Settings visit starts a new presentation: an old revocation
        // banner or status line must not leak into a later sign-in.
        state.revocation = .idle
        state.statusKey = nil
        state.sessions = .idle
        lastLoadedSessions = []
        currentSessionId = nil
        await loadStatus(generation: generation)
        guard generation == overviewGeneration else { return }
        await loadHosts(generation: generation)
        guard generation == overviewGeneration else { return }
        await loadSessions()
    }

    /// Loads instance status and connected computers without fetching Cloud app
    /// sessions, for Settings screens that do not render the session list.
    func loadOverview() async {
        guard !isBusy else { return }
        overviewGeneration &+= 1
        sessionsLoadGeneration &+= 1
        let generation = overviewGeneration
        state.revocation = .idle
        state.statusKey = nil
        state = AccountReduce.reduce(state, .sessionsLoaded([]))
        lastLoadedSessions = []
        currentSessionId = nil
        await loadStatus(generation: generation)
        guard generation == overviewGeneration else { return }
        await loadHosts(generation: generation)
    }

    func loadStatus() async {
        guard !isBusy else { return }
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
        guard !isBusy else { return }
        overviewGeneration &+= 1
        await loadHosts(generation: overviewGeneration)
    }

    private func loadHosts(generation: UInt64) async {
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
            try await bridge.dispatch(.refreshShell)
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

    func loadSessions() async {
        guard let cloud, let status else {
            currentSessionId = nil
            state = AccountReduce.reduce(state, .sessionsLoaded([]))
            return
        }
        guard !isBusy else { return }
        guard status.service == .cloud, status.accountState == .signedIn else {
            currentSessionId = nil
            state = AccountReduce.reduce(state, .sessionsLoaded([]))
            return
        }
        sessionsLoadGeneration &+= 1
        let generation = sessionsLoadGeneration
        state = AccountReduce.reduce(state, .sessionsLoadStarted)
        currentSessionId = nil
        do {
            let current = try await statusService?.currentCloudSessionId()
            guard generation == sessionsLoadGeneration else { return }
            currentSessionId = current
            let listed = try await cloud.cloudAccountSessions()
            guard generation == sessionsLoadGeneration else { return }
            let sessions = listed.map { session in
                AccountAppSession(
                    sessionId: session.sessionId,
                    instanceId: session.instanceId,
                    expiresAt: session.expiresAt,
                    state: session.state,
                    isCurrent: session.sessionId == current
                )
            }
            lastLoadedSessions = sessions
            state = AccountReduce.reduce(state, .sessionsLoaded(sessions))
        } catch {
            guard generation == sessionsLoadGeneration else { return }
            state = AccountReduce.reduce(state, .sessionsFailed(Self.code(for: error)))
        }
    }

    // MARK: - Default computer

    func selectDefaultHost(_ hostId: String) async {
        guard let statusService, !isBusy else { return }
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

    // MARK: - Cloud app sign-ins

    func revoke(session: AccountAppSession) async {
        guard let cloud, !isBusy else { return }
        await revoke(scope: .one(session.sessionId)) {
            try await cloud.cloudRevokeSession(id: session.sessionId)
        }
    }

    func revokeAllSessions() async {
        guard let cloud, !isBusy else { return }
        await revoke(scope: .all) {
            try await cloud.cloudRevokeAllSessions()
        }
    }

    private func revoke(
        scope: AccountSessionScope,
        operation: () async throws -> CloudAccountSessionState
    ) async {
        if case .loading = state.sessions {
            state = AccountReduce.reduce(state, .sessionsLoaded(lastLoadedSessions))
        }
        overviewGeneration &+= 1
        sessionsLoadGeneration &+= 1
        state = AccountReduce.reduce(state, .revokeStarted(scope))
        state = AccountReduce.reduce(state, .message(nil))
        do {
            let reportedState = try await operation()
            let affected: [String]
            switch scope {
            case .one(let id):
                affected = [id]
            case .all:
                affected = sessions.map(\.sessionId)
            }
            let result = AccountSessionRevocation(
                scope: scope,
                state: reportedState,
                affectedSessionIds: affected
            )
            state = AccountReduce.reduce(state, .revokeSettled(result))
            lastLoadedSessions = state.sessions.value ?? lastLoadedSessions
            let affectsCurrent: Bool
            switch scope {
            case .one(let id):
                affectsCurrent = id == currentSessionId
            case .all:
                affectsCurrent = true
            }
            state = AccountReduce.reduce(
                state,
                .message(
                    reportedState == .pending
                        ? .settingsAppSessionsPending
                        : .settingsAppSessionsRevoked
                )
            )
            if affectsCurrent {
                currentSessionId = nil
                onSignedOut?(reportedState == .pending)
            }
        } catch {
            state = AccountReduce.reduce(state, .revokeFailed(scope, Self.code(for: error)))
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
    var sessions: Load<[AccountAppSession]> = .idle
    var revocation: RevocationPhase = .idle
    var statusKey: L10nKey?

    var isRevoking: Bool {
        if case .revoking = revocation { return true }
        return false
    }
}

enum RevocationPhase: Equatable, Sendable {
    case idle
    case revoking(AccountSessionScope)
    case settled(AccountSessionRevocation)
    case failed(AppErrorCode)

    var scope: AccountSessionScope? {
        switch self {
        case .revoking(let scope):
            return scope
        case .settled(let result):
            return result.scope
        case .idle, .failed:
            return nil
        }
    }
}

enum AccountEvent: Equatable, Sendable {
    case statusLoadStarted
    case statusLoaded(InstanceStatus)
    case statusFailed(AppErrorCode)
    case defaultHostSelected(String)
    case defaultHostSucceeded
    case defaultHostFailed(AppErrorCode)
    case sessionsLoadStarted
    case sessionsLoaded([AccountAppSession])
    case sessionsFailed(AppErrorCode)
    case revokeStarted(AccountSessionScope)
    case revokeSettled(AccountSessionRevocation)
    case revokeFailed(AccountSessionScope, AppErrorCode)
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

        case .sessionsLoadStarted:
            state.sessions = .loading

        case .sessionsLoaded(let sessions):
            state.sessions = .loaded(sessions)

        case .sessionsFailed(let code):
            state.sessions = .failed(code)

        case .revokeStarted(let scope):
            state.revocation = .revoking(scope)

        case .revokeSettled(let result):
            state.revocation = .settled(result)
            if var sessions = state.sessions.value {
                for index in sessions.indices
                where result.affectedSessionIds.contains(sessions[index].sessionId) {
                    sessions[index].state = result.state
                }
                state.sessions = .loaded(sessions)
            }

        case .revokeFailed(_, let code):
            state.revocation = .failed(code)

        case .message(let key):
            state.statusKey = key
        }
        return state
    }
}
