// Live Cloud account adapter over the shared Rust application state machine.
//
// Every intent is an `AppAction`; the Rust controller owns attempt identity,
// account state, session revocation and directory policy. This extension only
// maps the projected `CloudSnapshot` onto the domain values the UI renders.

import Foundation
import WhaleReinMobile

extension LiveSessionService: CloudAccountService {
    func cloudAuthStart() async throws -> CloudAuthAttempt {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudAuthStart(environment: "production"))
        bridge.refresh(.shell)
        guard let attempt = bridge.shell?.cloud.authAttempt,
              let url = URL(string: attempt.url),
              !attempt.attemptId.isEmpty else {
            throw SessionServiceError(.unavailable)
        }
        return CloudAuthAttempt(url: url, attemptId: attempt.attemptId)
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudAuthComplete(callbackUrl: callbackURL.absoluteString))
        bridge.refresh(.shell)
        guard let account = bridge.shell?.cloud.account else {
            throw SessionServiceError(.unavailable)
        }
        return Self.map(account: account)
    }

    func cloudAuthCancel() async {
        guard let bridge = try? requireAppState() else { return }
        try? await bridge.dispatch(.cloudAuthCancel)
        bridge.refresh(.shell)
    }

    func cloudStatus() async throws -> CloudAccountStatus {
        let bridge = try requireAppState()
        try await dispatchAppState(.refreshShell)
        bridge.refresh(.shell)
        guard let cloud = bridge.shell?.cloud else {
            throw SessionServiceError(.unavailable)
        }
        return CloudAccountStatus(
            account: cloud.account.map(Self.map(account:)),
            logoutPending: cloud.logoutPending
        )
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        let bridge = try requireAppState()
        try await dispatchAppState(.refreshCloudAccount)
        bridge.refresh(.shell)
        guard let account = bridge.shell?.cloud.account else {
            throw SessionServiceError(.security)
        }
        return Self.map(account: account)
    }

    func cloudSignOut() async throws -> Bool {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudSignOut)
        bridge.refresh(.shell)
        // `logoutPending` is the authoritative result: a pending remote
        // sign-out keeps the local account cleared but reports `false`.
        return !(bridge.shell?.cloud.logoutPending ?? false)
    }

    func cloudAccountSessions() async throws -> [CloudAccountSession] {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudAccountSessions)
        bridge.refresh(.shell)
        return (bridge.shell?.cloud.sessions ?? []).map { session in
            CloudAccountSession(
                sessionId: session.sessionId,
                instanceId: session.instanceId,
                expiresAt: session.expiresAt,
                state: CloudAccountSessionState(rawValue: session.state) ?? .pending
            )
        }
    }

    func cloudRevokeSession(id: String) async throws -> CloudAccountSessionState {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudRevokeSession(sessionId: id))
        bridge.refresh(.shell)
        let state = bridge.shell?.cloud.sessions
            .first(where: { $0.sessionId == id })?
            .state
        return CloudAccountSessionState(rawValue: state ?? "") ?? .pending
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudRevokeAllSessions)
        bridge.refresh(.shell)
        // An account-wide revocation always clears the local account; the
        // retained pending sign-out record distinguishes a confirmed result.
        return (bridge.shell?.cloud.logoutPending ?? false) ? .pending : .revoked
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] {
        let bridge = try requireAppState()
        try await dispatchAppState(.cloudDirectory)
        bridge.refresh(.shell)
        return (bridge.shell?.cloud.directory ?? []).map(Self.map(host:))
    }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        let bridge = try requireAppState()
        try await dispatchAppState(.connectCloud(hostId: hostId))
        bridge.refresh(.shell)
        guard let connected = bridge.shell?.cloud.lastConnect else {
            throw SessionServiceError(.conflict)
        }
        // Core returned only after the grant was confirmed and recovery state
        // was persisted. The access URL is deliberately not mapped.
        return CloudConnectResult(
            operationId: connected.operationId,
            hostId: connected.hostId,
            deviceId: connected.deviceId,
            fingerprint: connected.fingerprint
        )
    }

    private static func map(account view: CloudAccountProfile) -> CloudAccount {
        CloudAccount(
            accountId: view.accountId,
            email: view.email,
            issuer: view.issuer,
            subject: view.subject,
            workspaceId: view.workspaceId
        )
    }

    private static func map(host view: CloudDirectoryHostEntry) -> CloudDirectoryHost {
        CloudDirectoryHost(
            hostId: view.hostId,
            displayName: view.displayName,
            enrolled: view.enrolled,
            online: view.online,
            presence: view.presence,
            observation: view.observation,
            enrollmentState: view.enrollmentState,
            pairingEligible: view.pairingEligible,
            deviceAccess: view.deviceAccess,
            agentCount: view.agentCount,
            connectedClients: view.connectedClients,
            summaryObservedAtUnixMs: view.summaryObservedAtUnixMs,
            summaryStale: view.summaryStale
        )
    }
}