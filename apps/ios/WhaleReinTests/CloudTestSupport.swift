// Shared deterministic doubles for Cloud sign-in / runtime regression tests.

import Foundation
@testable import WhaleRein

enum CloudTestFixtures {
    static let account = CloudAccount(
        accountId: "acct-1",
        email: "a@example.com",
        issuer: "issuer",
        subject: "subject",
        workspaceId: "workspace"
    )

    static func host(
        id: String = "host-a",
        access: String = "ready",
        online: Bool = true
    ) -> CloudDirectoryHost {
        let eligible = access == "none" || access == "absent" || access == "pending"
        return CloudDirectoryHost(
            hostId: id,
            displayName: "Computer \(id)",
            enrolled: !eligible,
            online: online,
            presence: online ? "online" : "offline",
            observation: "observed",
            enrollmentState: eligible ? "eligible" : "enrolled",
            pairingEligible: true,
            deviceAccess: access
        )
    }

    @MainActor
    static func model(
        _ fake: FakeCloudAccountService,
        authenticator: (any CloudWebAuthenticator)? = nil
    ) -> CloudSignInModel {
        CloudSignInModel(
            service: fake,
            fence: CloudSignInFence(instanceId: "instance-1", activationGeneration: 0),
            authenticator: authenticator,
            fenceIsCurrent: { true }
        )
    }
}

@MainActor
final class FakeCloudAuthenticator: CloudWebAuthenticator {
    var completion: (@MainActor (URL?, Error?) -> Void)?
    private(set) var cancelCount = 0

    func authenticate(
        url: URL,
        callbackURLScheme: String,
        ephemeral: Bool,
        completion: @escaping @MainActor (URL?, Error?) -> Void
    ) {
        self.completion = completion
    }

    func cancel() {
        cancelCount += 1
    }

    func finish(callbackURL: URL? = nil, error: Error? = nil) {
        completion?(callbackURL, error)
    }
}

@MainActor
final class FakeCloudAccountService: CloudAccountService {
    var account: CloudAccount?
    var refreshAccount: CloudAccount?
    var refreshError: Error?
    var refreshGateEnabled = false
    private(set) var refreshRequestCount = 0
    var logoutPending = false
    var statusError: Error?
    var hosts: [CloudDirectoryHost] = []
    var signOutResult = true
    var signOutError: Error?
    var signOutGateEnabled = false
    private(set) var signOutRequestCount = 0
    var authStartResult: CloudAuthAttempt?
    var authStartGateEnabled = false
    private(set) var authStartRequestCount = 0
    var authCompleteResult: CloudAccount?
    var authCompleteError: Error?
    private(set) var authCompleteRequestCount = 0
    private(set) var authCancelCount = 0
    var connectError: Error?
    var connectGateEnabled = true
    var hostsGateEnabled = false
    private(set) var hostsRequestCount = 0
    var hostsError: Error?
    var sessions: [CloudAccountSession] = []
    var sessionsError: Error?
    var revokeState: CloudAccountSessionState = .revoked
    var revokeAllState: CloudAccountSessionState?
    var revokeError: Error?
    var revokeGateEnabled = false
    private(set) var revokeRequestCount = 0
    private(set) var revokedSessionIds: [String] = []
    private(set) var revokeAllCount = 0
    var sessionsGateEnabled = false
    private(set) var sessionsRequestCount = 0
    private(set) var connectHostIds: [String] = []
    var onConnectCloud: ((String) -> Void)?

    private var connectContinuations: [String: CheckedContinuation<CloudConnectResult, Error>] = [:]
    private var connectStartWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var pendingConnectResults: [String: CloudConnectResult] = [:]
    private var refreshContinuation: CheckedContinuation<CloudAccount, Error>?
    private var refreshStartedContinuation: CheckedContinuation<Void, Never>?
    private var authStartContinuation: CheckedContinuation<CloudAuthAttempt, Error>?
    private var authStartStartedContinuation: CheckedContinuation<Void, Never>?
    private var pendingAuthStart: Result<CloudAuthAttempt, Error>?
    private var hostsContinuations: [CheckedContinuation<[CloudDirectoryHost], Error>] = []
    private var hostsStartedWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var sessionsContinuation: CheckedContinuation<[CloudAccountSession], Error>?
    private var sessionsStartedContinuation: CheckedContinuation<Void, Never>?
    private var signOutContinuation: CheckedContinuation<Void, Error>?
    private var pendingSignOut: Result<Void, Error>?
    private var signOutStartWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var revokeContinuation: CheckedContinuation<CloudAccountSessionState, Error>?
    private var pendingRevokeSessionId: String?

    func cloudAuthStart() async throws -> CloudAuthAttempt {
        authStartRequestCount += 1
        if authStartGateEnabled {
            if let waiter = authStartStartedContinuation {
                authStartStartedContinuation = nil
                waiter.resume()
            }
            if let pending = pendingAuthStart {
                pendingAuthStart = nil
                return try pending.get()
            }
            return try await withCheckedThrowingContinuation { continuation in
                authStartContinuation = continuation
            }
        }
        if let authStartResult { return authStartResult }
        throw SessionServiceError(.unavailable)
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        authCompleteRequestCount += 1
        if let authCompleteError { throw authCompleteError }
        if let authCompleteResult { return authCompleteResult }
        throw SessionServiceError(.unavailable)
    }

    func cloudAuthCancel() async {
        authCancelCount += 1
    }

    func waitForAuthStart() async {
        if authStartRequestCount > 0 { return }
        await withCheckedContinuation { continuation in
            if authStartRequestCount > 0 {
                continuation.resume()
            } else {
                authStartStartedContinuation = continuation
            }
        }
    }

    func releaseAuthStart(result: CloudAuthAttempt? = nil) {
        let value: Result<CloudAuthAttempt, Error>
        if let result {
            value = .success(result)
        } else if let authStartResult {
            value = .success(authStartResult)
        } else {
            value = .failure(SessionServiceError(.unavailable))
        }
        if let continuation = authStartContinuation {
            authStartContinuation = nil
            continuation.resume(with: value)
        } else {
            pendingAuthStart = value
        }
    }

    func cloudStatus() async throws -> CloudAccountStatus {
        if let statusError { throw statusError }
        return CloudAccountStatus(account: account, logoutPending: logoutPending)
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        refreshRequestCount += 1
        if refreshGateEnabled {
            if let waiter = refreshStartedContinuation {
                refreshStartedContinuation = nil
                waiter.resume()
            }
            return try await withCheckedThrowingContinuation { continuation in
                refreshContinuation = continuation
            }
        }
        if let refreshError { throw refreshError }
        if let refreshAccount { return refreshAccount }
        if let account { return account }
        throw SessionServiceError(.unavailable)
    }

    func waitForRefreshStart() async {
        if refreshRequestCount > 0 { return }
        await withCheckedContinuation { continuation in
            if refreshRequestCount > 0 {
                continuation.resume()
            } else {
                refreshStartedContinuation = continuation
            }
        }
    }

    func releaseRefresh() {
        guard let continuation = refreshContinuation else { return }
        refreshContinuation = nil
        if let refreshError {
            continuation.resume(throwing: refreshError)
        } else if let refreshAccount {
            continuation.resume(returning: refreshAccount)
        } else if let account {
            continuation.resume(returning: account)
        } else {
            continuation.resume(throwing: SessionServiceError(.unavailable))
        }
    }

    func cloudSignOut() async throws -> Bool {
        signOutRequestCount += 1
        let started = signOutStartWaiters.filter { $0.0 <= signOutRequestCount }
        signOutStartWaiters.removeAll { $0.0 <= signOutRequestCount }
        for (_, waiter) in started {
            waiter.resume()
        }
        if signOutGateEnabled {
            if let pending = pendingSignOut {
                pendingSignOut = nil
                try pending.get()
                return signOutResult
            }
            try await withCheckedThrowingContinuation { continuation in
                signOutContinuation = continuation
            }
            return signOutResult
        }
        if let signOutError { throw signOutError }
        return signOutResult
    }

    func waitForSignOutStart(count: Int = 1) async {
        if signOutRequestCount >= count { return }
        await withCheckedContinuation { continuation in
            if signOutRequestCount >= count {
                continuation.resume()
            } else {
                signOutStartWaiters.append((count, continuation))
            }
        }
    }

    func releaseSignOut(result: Result<Void, Error> = .success(())) {
        if let continuation = signOutContinuation {
            signOutContinuation = nil
            continuation.resume(with: result)
        } else {
            pendingSignOut = result
        }
    }

    func cloudAccountSessions() async throws -> [CloudAccountSession] {
        if let sessionsError { throw sessionsError }
        sessionsRequestCount += 1
        if sessionsGateEnabled {
            if let waiter = sessionsStartedContinuation {
                sessionsStartedContinuation = nil
                waiter.resume()
            }
            return try await withCheckedThrowingContinuation { continuation in
                sessionsContinuation = continuation
            }
        }
        return sessions
    }

    func waitForSessionsStart() async {
        if sessionsRequestCount > 0 { return }
        await withCheckedContinuation { continuation in
            if sessionsRequestCount > 0 {
                continuation.resume()
            } else {
                sessionsStartedContinuation = continuation
            }
        }
    }

    func releaseSessions() {
        let continuation = sessionsContinuation
        sessionsContinuation = nil
        continuation?.resume(returning: sessions)
    }

    func cloudRevokeSession(id: String) async throws -> CloudAccountSessionState {
        revokeRequestCount += 1
        if let revokeError { throw revokeError }
        if revokeGateEnabled {
            pendingRevokeSessionId = id
            return try await withCheckedThrowingContinuation { continuation in
                revokeContinuation = continuation
            }
        }
        revokedSessionIds.append(id)
        return revokeState
    }

    func releaseRevoke(state: CloudAccountSessionState? = nil) {
        if let id = pendingRevokeSessionId {
            pendingRevokeSessionId = nil
            revokedSessionIds.append(id)
        }
        let continuation = revokeContinuation
        revokeContinuation = nil
        continuation?.resume(returning: state ?? revokeState)
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        if let revokeError { throw revokeError }
        revokeAllCount += 1
        return revokeAllState ?? revokeState
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] {
        hostsRequestCount += 1
        let started = hostsStartedWaiters.filter { $0.0 <= hostsRequestCount }
        hostsStartedWaiters.removeAll { $0.0 <= hostsRequestCount }
        for (_, waiter) in started {
            waiter.resume()
        }
        if hostsGateEnabled {
            return try await withCheckedThrowingContinuation { continuation in
                hostsContinuations.append(continuation)
            }
        }
        if let hostsError { throw hostsError }
        return hosts
    }

    func waitForHostsRequest(_ count: Int) async {
        guard hostsRequestCount < count else { return }
        await withCheckedContinuation { continuation in
            hostsStartedWaiters.append((count, continuation))
        }
    }

    func releaseHosts(
        _ index: Int,
        with result: Result<[CloudDirectoryHost], Error>
    ) {
        guard hostsContinuations.indices.contains(index) else { return }
        let continuation = hostsContinuations.remove(at: index)
        continuation.resume(with: result)
    }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        connectHostIds.append(hostId)
        onConnectCloud?(hostId)
        let started = connectStartWaiters.filter { $0.0 <= connectHostIds.count }
        connectStartWaiters.removeAll { $0.0 <= connectHostIds.count }
        for (_, waiter) in started {
            waiter.resume()
        }
        if let connectError { throw connectError }
        if !connectGateEnabled {
            return CloudConnectResult(
                operationId: nil,
                hostId: hostId,
                deviceId: "device-1",
                fingerprint: "fingerprint-1"
            )
        }
        if let pending = pendingConnectResults.removeValue(forKey: hostId) {
            return pending
        }
        return try await withCheckedThrowingContinuation { continuation in
            connectContinuations[hostId] = continuation
        }
    }

    func waitForConnectStart(count: Int = 1) async {
        if connectHostIds.count >= count { return }
        await withCheckedContinuation { continuation in
            if connectHostIds.count >= count {
                continuation.resume()
            } else {
                connectStartWaiters.append((count, continuation))
            }
        }
    }

    func releaseConnect(hostId: String? = nil) {
        let resolvedHostId = hostId ?? connectHostIds.last ?? "host-a"
        let resolved = CloudConnectResult(
            operationId: nil,
            hostId: resolvedHostId,
            deviceId: "device-1",
            fingerprint: "fingerprint-1"
        )
        if let continuation = connectContinuations.removeValue(forKey: resolvedHostId) {
            continuation.resume(returning: resolved)
        } else {
            pendingConnectResults[resolvedHostId] = resolved
        }
    }
}

@MainActor
func makePatrolRuntime(
    backgroundExecution: (any BackgroundExecutionProviding)? = nil,
    appLog: AppLog = .shared
) throws -> (AppRuntime, URL) {
    let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent("WhaleReinPatrolTest-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let configuration = AppComposition.makeFixtureConfigurationStore(dataDirectory: directory)
    let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
    bridge.dataDirectory = directory
    let environment = AppEnvironment(
        appVersion: "0.1.0-test",
        dataDirectory: directory,
        scenario: .normal,
        clock: SystemClock(),
        uuid: UUID.init,
        configuration: configuration,
        activeInstance: configuration.activeInstance,
        usesFixtures: true,
        bridgeFactory: { _ in try AppStateBridge.scenario("sessions.multi-workspace") },
        backgroundExecution: backgroundExecution ?? FakeBackgroundExecutionProvider()
    )
    let runtime = AppRuntime(environment: environment, bridge: bridge, appLog: appLog)
    return (runtime, directory)
}
