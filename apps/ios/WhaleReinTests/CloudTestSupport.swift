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
    static func model(_ fake: FakeCloudAccountService) -> CloudSignInModel {
        CloudSignInModel(
            service: fake,
            fence: CloudSignInFence(instanceId: "instance-1", activationGeneration: 0),
            fenceIsCurrent: { true }
        )
    }
}

@MainActor
final class FakeCloudAccountService: CloudAccountService {
    var account: CloudAccount?
    var refreshAccount: CloudAccount?
    var refreshError: Error?
    var logoutPending = false
    var hosts: [CloudDirectoryHost] = []
    var signOutResult = true
    var signOutError: Error?
    var connectError: Error?
    var connectGateEnabled = true
    var sessions: [CloudAccountSession] = []
    var sessionsError: Error?
    var revokeState: CloudAccountSessionState = .revoked
    var revokeAllState: CloudAccountSessionState?
    var revokeError: Error?
    private(set) var revokedSessionIds: [String] = []
    private(set) var revokeAllCount = 0
    var sessionsGateEnabled = false
    private(set) var sessionsRequestCount = 0
    private(set) var connectHostIds: [String] = []
    var onConnectCloud: ((String) -> Void)?

    private var connectContinuation: CheckedContinuation<CloudConnectResult, Error>?
    private var connectStartedContinuation: CheckedContinuation<Void, Never>?
    private var pendingConnectResult: CloudConnectResult?
    private var sessionsContinuation: CheckedContinuation<[CloudAccountSession], Error>?
    private var sessionsStartedContinuation: CheckedContinuation<Void, Never>?

    func cloudAuthStart() async throws -> CloudAuthAttempt {
        throw SessionServiceError(.unavailable)
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        throw SessionServiceError(.unavailable)
    }

    func cloudAuthCancel() async {}

    func cloudStatus() async throws -> CloudAccountStatus {
        CloudAccountStatus(account: account, logoutPending: logoutPending)
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        if let refreshError { throw refreshError }
        if let refreshAccount { return refreshAccount }
        if let account { return account }
        throw SessionServiceError(.unavailable)
    }

    func cloudSignOut() async throws -> Bool {
        if let signOutError { throw signOutError }
        return signOutResult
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
        if let revokeError { throw revokeError }
        revokedSessionIds.append(id)
        return revokeState
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        if let revokeError { throw revokeError }
        revokeAllCount += 1
        return revokeAllState ?? revokeState
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] { hosts }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        connectHostIds.append(hostId)
        onConnectCloud?(hostId)
        if let connectError { throw connectError }
        if !connectGateEnabled {
            return CloudConnectResult(
                operationId: nil,
                hostId: hostId,
                deviceId: "device-1",
                fingerprint: "fingerprint-1"
            )
        }
        if let waiter = connectStartedContinuation {
            connectStartedContinuation = nil
            waiter.resume()
        }
        if let pending = pendingConnectResult {
            pendingConnectResult = nil
            return pending
        }
        return try await withCheckedThrowingContinuation { continuation in
            connectContinuation = continuation
        }
    }

    func waitForConnectStart() async {
        if !connectHostIds.isEmpty { return }
        await withCheckedContinuation { continuation in
            if !connectHostIds.isEmpty {
                continuation.resume()
            } else {
                connectStartedContinuation = continuation
            }
        }
    }

    func releaseConnect(hostId: String? = nil) {
        let resolved = CloudConnectResult(
            operationId: nil,
            hostId: hostId ?? connectHostIds.last ?? "host-a",
            deviceId: "device-1",
            fingerprint: "fingerprint-1"
        )
        if let continuation = connectContinuation {
            connectContinuation = nil
            continuation.resume(returning: resolved)
        } else {
            pendingConnectResult = resolved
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
