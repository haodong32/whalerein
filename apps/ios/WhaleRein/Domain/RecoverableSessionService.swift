// A SessionService that can recover from an unavailable device Keychain.
//
// At launch the real service cannot be constructed while the device is locked
// (Keychain interaction is not allowed). This wrapper presents a recoverable
// state instead of a generic failure: each protocol call attempts construction
// once, and the user (or a foreground transition) can retry after unlocking.
// It never spins or retries on a timer.

import Foundation
import WhaleReinMobile

@MainActor
final class RecoverableSessionService: SessionService {
    private(set) var lastFailureCode: AppErrorCode
    private(set) var recoveryAttempts = 0
    private var underlying: (any SessionService)?

    private var opening: Task<any SessionService, Error>?
    private let factory: @MainActor () async throws -> any SessionService
    private let fallbackInstanceId: String

    init(
        failureCode: AppErrorCode = .keychainUnavailable,
        instanceId: String = "unavailable",
        factory: @escaping @MainActor () async throws -> any SessionService
    ) {
        self.lastFailureCode = failureCode
        self.fallbackInstanceId = instanceId
        self.factory = factory
    }

    var isRecovered: Bool { underlying != nil }

    var instanceId: String { underlying?.instanceId ?? fallbackInstanceId }

    var coreRevision: String { underlying?.coreRevision ?? "unavailable" }

    var appVersion: String {
        underlying?.appVersion
            ?? (Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String)
            ?? "0.1.0"
    }

    private func current() async throws -> any SessionService {
        if let underlying { return underlying }
        if let opening { return try await opening.value }
        recoveryAttempts += 1
        let attempt = Task {
            defer { opening = nil }
            do {
                let service = try await factory()
                underlying = service
                return service
            } catch let error as SessionServiceError {
                lastFailureCode = error.code
                throw error
            } catch {
                throw SessionServiceError(lastFailureCode)
            }
        }
        opening = attempt
        return try await attempt.value
    }

    // MARK: - Pairing

    func pairingStart(invitation: String) async throws -> PairingPrompt {
        try await current().pairingStart(invitation: invitation)
    }

    func pairingDecide(approved: Bool, expectedFingerprint: String?) async throws {
        try await current().pairingDecide(approved: approved, expectedFingerprint: expectedFingerprint)
    }

    func pairingCancel() async {
        await underlying?.pairingCancel()
    }

    // MARK: - Hosts and sessions

    // MARK: - Drafts

    func saveDraft(hostId: String, sessionId: String, text: String) async throws {
        try await current().saveDraft(hostId: hostId, sessionId: sessionId, text: text)
    }

    func loadDraft(hostId: String, sessionId: String) async throws -> String? {
        try await current().loadDraft(hostId: hostId, sessionId: sessionId)
    }

    func clearDraft(hostId: String, sessionId: String) async throws {
        try await current().clearDraft(hostId: hostId, sessionId: sessionId)
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool) async throws -> DiagnosticsCapture {
        try await current().diagnosticsCapture(refresh: refresh)
    }

    func clearDiagnostics() async throws {
        try await current().clearDiagnostics()
    }

    func diagnosticsLocalHosts(for capture: DiagnosticsCapture) async -> [DiagnosticsLocalHost] {
        guard let service = try? await current() else { return [] }
        return await service.diagnosticsLocalHosts(for: capture)
    }

    // MARK: - Device lifecycle

    func forgetDevice() async throws {
        try await current().forgetDevice()
    }

    func revoke() async throws {
        try await current().revoke()
    }

    // MARK: - Instance status

    func instanceStatus() async throws -> InstanceStatus {
        try await statusService().instanceStatus()
    }

    func defaultHost() async throws -> String? {
        try await statusService().defaultHost()
    }

    func selectDefaultHost(hostId: String) async throws {
        try await statusService().selectDefaultHost(hostId: hostId)
    }

    func currentCloudSessionId() async throws -> String? {
        try await statusService().currentCloudSessionId()
    }

    private func statusService() async throws -> any InstanceStatusService {
        guard let service = try await current() as? any InstanceStatusService else {
            throw SessionServiceError(.unavailable)
        }
        return service
    }
}

extension RecoverableSessionService: InstanceStatusService {}

// The recoverable wrapper must keep presenting the Cloud account and retained
// operation surfaces while the Keychain is unavailable. Without these
// forwarders the shell would decide the instance has no Cloud account at all,
// so a locked-device launch would hide sign-out, the directory and recovery
// even though the same Core state is restored after unlock.
extension RecoverableSessionService: CloudAccountService {
    func cloudAuthStart() async throws -> CloudAuthAttempt {
        try await cloudService().cloudAuthStart()
    }

    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount {
        try await cloudService().cloudAuthComplete(callbackURL: callbackURL)
    }

    func cloudAuthCancel() async {
        try? await cloudService().cloudAuthCancel()
    }

    func cloudStatus() async throws -> CloudAccountStatus {
        try await cloudService().cloudStatus()
    }

    func cloudRefreshStatus() async throws -> CloudAccount {
        try await cloudService().cloudRefreshStatus()
    }

    func cloudSignOut() async throws -> Bool {
        try await cloudService().cloudSignOut()
    }

    func cloudAccountSessions() async throws -> [CloudAccountSession] {
        try await cloudService().cloudAccountSessions()
    }

    func cloudRevokeSession(id: String) async throws -> CloudAccountSessionState {
        try await cloudService().cloudRevokeSession(id: id)
    }

    func cloudRevokeAllSessions() async throws -> CloudAccountSessionState {
        try await cloudService().cloudRevokeAllSessions()
    }

    func cloudHosts() async throws -> [CloudDirectoryHost] {
        try await cloudService().cloudHosts()
    }

    func connectCloud(hostId: String) async throws -> CloudConnectResult {
        try await cloudService().connectCloud(hostId: hostId)
    }

    private func cloudService() async throws -> any CloudAccountService {
        guard let service = try await current() as? any CloudAccountService else {
            throw SessionServiceError(.unsupportedCapability)
        }
        return service
    }
}

extension RecoverableSessionService: OperationRecoveryService {
    func listRetainedOperations() async throws -> [OperationReceipt] {
        try await recoveryService().listRetainedOperations()
    }

    func recoverSend(operationId: String, follow: Bool) async throws -> OperationReceipt {
        try await recoveryService().recoverSend(operationId: operationId, follow: follow)
    }

    func readMessage(_ reference: MessageReference) async throws -> ConversationMessage {
        try await recoveryService().readMessage(reference)
    }

    private func recoveryService() async throws -> any OperationRecoveryService {
        guard let service = try await current() as? any OperationRecoveryService else {
            throw SessionServiceError(.unsupportedCapability)
        }
        return service
    }
}

@MainActor
extension RecoverableSessionService: SessionInventoryFallback {
    func hosts() async throws -> [HostSummary] {
        let service = try await current()
        if let fallback = service as? any SessionInventoryFallback {
            return try await fallback.hosts()
        }
        guard let bridge = (service as? any AppStateProviding)?
            .appStateBridge(hostId: "", sessionId: "") else { return [] }
        try await bridge.dispatch(.refreshShell)
        return (bridge.shell?.hosts ?? []).map(HostListModel.summary)
    }

    func sessions(hostId: String) async throws -> [SessionSummary] {
        let service = try await current()
        if let fallback = service as? any SessionInventoryFallback {
            return try await fallback.sessions(hostId: hostId)
        }
        guard let bridge = (service as? any AppStateProviding)?
            .appStateBridge(hostId: hostId, sessionId: "") else { return [] }
        try await bridge.dispatch(.loadSessions(hostId: hostId))
        guard let list = bridge.sessionList, list.hostId == hostId else { return [] }
        return list.rows.map(Self.summary(row:))
    }

    func cachedSessions(hostId: String) async throws -> [SessionSummary] {
        let service = try await current()
        if let fallback = service as? any SessionInventoryFallback {
            return try await fallback.cachedSessions(hostId: hostId)
        }
        return try await sessions(hostId: hostId)
    }

    private static func summary(row: SessionRow) -> SessionSummary {
        SessionSummary(
            sessionId: row.sessionId,
            title: row.title,
            updatedAtUnixMs: row.updatedAtUnixMs,
            cwd: row.cwd,
            running: row.running,
            archived: row.archived,
            agentId: row.instanceId.isEmpty ? nil : row.instanceId
        )
    }
}

@MainActor
extension RecoverableSessionService: AppStateProviding {
    /// Forward the shared controller only after the underlying service exists.
    /// Before recovery every bridge-backed read presents the recoverable error.
    func appStateBridge(hostId: String, sessionId: String) -> AppStateBridge? {
        (underlying as? any AppStateProviding)?
            .appStateBridge(hostId: hostId, sessionId: sessionId)
    }

    var pairingUsesAppState: Bool {
        (underlying as? any AppStateProviding)?.pairingUsesAppState ?? false
    }
}
