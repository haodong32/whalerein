// Thin Core-backed service methods on AppStateBridge for Cloud account,
// instance status, diagnostics and device lifecycle.

import Foundation
import WhaleReinMobile

extension AppStateBridge: CloudAccountService, InstanceStatusService {
    var coreRevision: String { WhaleReinMobile.coreRevision() }

    // MARK: - Device lifecycle

    func forgetDevice() async throws {
        #if DEBUG
        if let forgetDeviceOverride {
            try await forgetDeviceOverride()
            return
        }
        #endif
        try await dispatchMapped(.forgetDevice)
    }

    func forgetLocalDevice() async throws {
        try await dispatchMapped(.forgetLocalDevice)
    }

    func revokeDevice() async throws {
        try await dispatchMapped(.revokeDevice)
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool, appVersion: String) async throws -> DiagnosticsCapture {
        try await dispatchMapped(refresh ? .refreshDiagnostics : .loadDiagnostics)
        self.refresh(.diagnostics)
        guard let snapshot = diagnostics, !snapshot.documentText.isEmpty else {
            let code = diagnostics?.error.map(Self.appErrorCode) ?? .unavailable
            throw SessionServiceError(code)
        }
        return DiagnosticsCapture(
            text: snapshot.documentText,
            bytes: snapshot.document,
            localHostRefs: snapshot.hosts.reduce(into: [:]) { refs, host in
                refs[host.label] = host.hostRef
            },
            redactionFields: snapshot.redactedFields,
            appVersion: appVersion,
            coreVersion: coreRevision
        )
    }

    func clearDiagnostics() async throws {
        try await dispatchMapped(.clearDiagnostics)
    }

    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost] {
        guard !capture.localHostRefs.isEmpty else { return [] }
        let directory = (shell?.cloud.directory ?? []).map(Self.map(host:))
        var byID: [String: CloudDirectoryHost] = [:]
        for host in directory { byID[host.hostId] = host }
        return capture.localHostRefs.compactMap { label, ref in
            guard let host = byID[ref],
                  case .authorized = host.access,
                  !host.displayName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                return nil
            }
            return DiagnosticsLocalHost(label: label, displayName: host.displayName, osFamily: nil)
        }
    }

    // MARK: - InstanceStatusService

    func instanceStatus() async throws -> InstanceStatus {
        try await dispatchMapped(.refreshShell)
        await Task.yield()
        refreshAll()
        return InstanceStatus(
            service: InstanceServiceKind(rawValue: shell?.service ?? "") ?? .standalone,
            testingEnvironment: shell?.testingEnvironment,
            instanceId: shell?.instanceId,
            accountState: InstanceAccountState(rawValue: shell?.accountState ?? "") ?? .signedOut,
            remoteSignoutPending: shell?.remoteSignoutPending ?? false,
            defaultHost: shell?.defaultHost,
            deviceAccess: InstanceDeviceAccess(rawValue: shell?.deviceAccess ?? "") ?? .unavailable,
            configPath: shell?.configPath ?? "",
            dataDir: shell?.dataDir ?? ""
        )
    }

    func defaultHost() async throws -> String? {
        try await dispatchMapped(.refreshShell)
        await Task.yield()
        refreshAll()
        return shell?.defaultHost
    }

    func selectDefaultHost(hostId: String) async throws {
        switch await selectDefaultHostCoalesced(hostId) {
        case .success:
            await Task.yield()
            refreshAll()
        case .superseded:
            return
        case .failure(let code):
            throw SessionServiceError(code)
        }
    }

    func currentCloudSessionId() async throws -> String? {
        try await dispatchMapped(.refreshShell)
        await Task.yield()
        refreshAll()
        return shell?.cloud.currentSessionId
    }

    // MARK: - CloudAccountService

    func cloudAuthStart() async throws -> CloudAuthAttempt {
        try await dispatchMapped(.cloudAuthStart(environment: "production"))
        refresh(.shell)
        guard let attempt = shell?.cloud.authAttempt,
              let url = URL(string: attempt.url),
              !attempt.attemptId.isEmpty else {
            throw SessionServiceError(.unavailable)
        }
        return CloudAuthAttempt(url: url, attemptId: attempt.attemptId)
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        try await dispatchMapped(.cloudAuthComplete(callbackUrl: callbackURL.absoluteString))
        refresh(.shell)
        guard let account = shell?.cloud.account else {
            throw SessionServiceError(.unavailable)
        }
        return Self.map(account: account)
    }

    func cloudAuthCancel() async {
        await dispatchBestEffort(.cloudAuthCancel)
        refresh(.shell)
    }

    func cloudStatus() async throws -> CloudAccountStatus {
        try await dispatchMapped(.refreshShell)
        refresh(.shell)
        guard let cloud = shell?.cloud else {
            throw SessionServiceError(.unavailable)
        }
        return CloudAccountStatus(
            account: cloud.account.map(Self.map(account:)),
            logoutPending: cloud.logoutPending
        )
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        defer { refresh(.shell) }
        try await dispatchMapped(.refreshCloudAccount)
        refresh(.shell)
        guard let account = shell?.cloud.account else {
            throw SessionServiceError(.security)
        }
        return Self.map(account: account)
    }

    func cloudSignOut() async throws -> Bool {
        try await dispatchMapped(.cloudSignOut)
        refresh(.shell)
        return !(shell?.cloud.logoutPending ?? false)
    }

    func cloudAccountSessions() async throws -> [CloudAccountSession] {
        try await dispatchMapped(.cloudAccountSessions)
        refresh(.shell)
        return (shell?.cloud.sessions ?? []).map { session in
            CloudAccountSession(
                sessionId: session.sessionId,
                instanceId: session.instanceId,
                expiresAt: session.expiresAt,
                state: CloudAccountSessionState(rawValue: session.state) ?? .pending
            )
        }
    }

    func cloudRevokeSession(id: String) async throws -> CloudAccountSessionState {
        try await dispatchMapped(.cloudRevokeSession(sessionId: id))
        refresh(.shell)
        let state = shell?.cloud.sessions.first(where: { $0.sessionId == id })?.state
        return CloudAccountSessionState(rawValue: state ?? "") ?? .pending
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        try await dispatchMapped(.cloudRevokeAllSessions)
        refresh(.shell)
        return (shell?.cloud.logoutPending ?? false) ? .pending : .revoked
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] {
        try await dispatchMapped(.cloudDirectory)
        refresh(.shell)
        return (shell?.cloud.directory ?? []).map(Self.map(host:))
    }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        try await dispatchMapped(.connectCloud(hostId: hostId))
        refresh(.shell)
        guard let connected = shell?.cloud.lastConnect else {
            throw SessionServiceError(.conflict)
        }
        return CloudConnectResult(
            operationId: connected.operationId,
            hostId: connected.hostId,
            deviceId: connected.deviceId,
            fingerprint: connected.fingerprint
        )
    }

    // MARK: - Helpers

    private func dispatchMapped(_ action: AppAction) async throws {
        do {
            try await dispatch(action)
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        }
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
