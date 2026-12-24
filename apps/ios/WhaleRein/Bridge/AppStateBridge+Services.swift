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
        refresh(.shell)
    }

    func forgetLocalDevice() async throws {
        try await dispatchMapped(.forgetLocalDevice)
        refresh(.shell)
    }

    func revokeDevice() async throws {
        try await dispatchMapped(.revokeDevice)
    }

    // MARK: - Diagnostics

    func diagnosticsCapture(refresh: Bool, appVersion: String) async throws -> DiagnosticsCapture {
        try await dispatchMapped(refresh ? .refreshDiagnostics : .loadDiagnostics)
        self.refresh(.diagnostics)
        guard let snapshot = diagnostics,
              !snapshot.documentText.isEmpty,
              let summary = snapshot.structured else {
            let code = diagnostics?.error.map(Self.appErrorCode) ?? .unavailable
            throw SessionServiceError(code)
        }
        return DiagnosticsCapture(
            text: snapshot.documentText,
            bytes: snapshot.document,
            localHostRefs: snapshot.hosts.reduce(into: [:]) { refs, host in
                refs[host.label] = host.hostRef
            },
            appVersion: appVersion,
            summary: summary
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
            service: Self.map(service: shell?.serviceKind ?? .unknown),
            testingEnvironment: shell?.testingEnvironment,
            instanceId: shell?.instanceId,
            accountState: Self.map(account: shell?.accountPhase ?? .unknown),
            remoteSignoutPending: shell?.remoteSignoutPending ?? false,
            defaultHost: shell?.defaultHost,
            deviceAccess: Self.map(deviceAccess: shell?.deviceAccessState ?? .unknown),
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

    // MARK: - CloudAccountService

    /// Core's pushed Cloud projection. The presentation renders the phase,
    /// directory freshness, landing decision and quota retry from here; this
    /// is a pure read of the last published shell snapshot.
    var cloudProjection: CloudCoreProjection {
        guard let cloud = shell?.cloud else { return CloudCoreProjection() }
        return CloudCoreProjection(
            phase: Self.map(phase: cloud.phase),
            account: cloud.account.map(Self.map(account:)),
            logoutPending: cloud.logoutPending,
            environment: cloud.environment,
            directory: cloud.directory.map(Self.map(host:)),
            directoryFresh: cloud.directoryFresh,
            landing: Self.map(landing: cloud.landing),
            connectingHostId: cloud.connectingHostId,
            removalRetry: cloud.removalRetry.map {
                CloudRemovalRetry(hostId: $0.hostId, connecting: $0.state == .connecting)
            },
            lastConnectHostId: cloud.lastConnect?.hostId,
            devices: cloud.devices.map(Self.map(device:)),
            deviceLimit: cloud.deviceLimit,
            activeDeviceCount: cloud.activeDeviceCount
        )
    }

    func cloudAuthStart() async throws -> CloudAuthAttempt {
        // Core derives the environment from the opened instance; the shell
        // never hard-codes one.
        try await dispatchMapped(.cloudAuthStartFromInstance)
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

    func cloudDevices() async throws -> CloudDeviceDirectory {
        try await dispatchMapped(.cloudDevices)
        refresh(.shell)
        let cloud = shell?.cloud
        let devices = (cloud?.devices ?? []).map(Self.map(device:))
        return CloudDeviceDirectory(
            devices: devices,
            limit: cloud?.deviceLimit ?? 0,
            activeCount: cloud?.activeDeviceCount ?? 0
        )
    }

    func revokeCloudDevice(clientId: String) async throws {
        try await dispatchMapped(.cloudRevokeDevice(clientId: clientId))
        refresh(.shell)
    }

    func removeCloudHost(hostId: String) async throws {
        try await dispatchMapped(.cloudRemoveHost(hostId: hostId))
        refresh(.shell)
    }

    // MARK: - Standalone hosts

    /// Remove one paired self-hosted computer: its pin, host-scoped cache rows
    /// and live observation. Core keeps the instance paired and promotes
    /// another remaining Host when one exists.
    func removeStandaloneHost(hostId: String) async throws {
        try await dispatchMapped(.removeStandaloneHost(hostId: hostId))
        refresh(.shell)
    }

    // MARK: - Helpers

    private func dispatchMapped(_ action: AppAction) async throws {
        do {
            try await dispatch(action)
        } catch let error as FfiError {
            throw SessionServiceError(Self.appErrorCode(error.code))
        }
    }

    static func map(account view: CloudAccountProfile) -> CloudAccount {
        CloudAccount(
            accountId: view.accountId,
            email: view.email,
            issuer: view.issuer,
            subject: view.subject,
            workspaceId: view.workspaceId
        )
    }

    nonisolated static func map(phase view: WhaleReinMobile.CloudPhase) -> CloudCorePhase {
        switch view {
        case .signedOut: .signedOut
        case .starting: .starting
        case .signedIn: .signedIn
        case .ending: .ending
        }
    }

    nonisolated static func map(
        landing view: WhaleReinMobile.CloudLandingAction
    ) -> CloudCoreLandingAction {
        switch view {
        case .showPicker: .showPicker
        case .openAuthorized(let hostId): .openAuthorized(hostId: hostId)
        case .autoConnect(let hostId): .autoConnect(hostId: hostId)
        }
    }

    nonisolated static func map(device entry: CloudClientDeviceInfo) -> CloudClientDevice {
        CloudClientDevice(
            clientId: entry.clientId,
            deviceName: entry.deviceName,
            platform: entry.platform,
            state: Self.map(deviceState: entry.stateKind),
            createdAt: entry.createdAt,
            lastSeenAt: entry.lastSeenAt,
            isCurrent: entry.isCurrent
        )
    }

    nonisolated static func map(host view: CloudDirectoryHostEntry) -> CloudDirectoryHost {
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
            access: Self.map(access: view.access),
            agentCount: view.agentCount,
            connectedClients: view.connectedClients,
            summaryObservedAtUnixMs: view.summaryObservedAtUnixMs,
            summaryStale: view.summaryStale
        )
    }

    /// Exhaustive Core-to-view mapping for the typed shell classification. The
    /// view-facing mirrors have no `unknown`, so the Core `unknown` variant
    /// keeps the previous string fallback.
    nonisolated static func map(
        service view: WhaleReinMobile.InstanceServiceKind
    ) -> InstanceServiceKind {
        switch view {
        case .cloud: .cloud
        case .standalone: .standalone
        case .unknown: .standalone
        }
    }

    nonisolated static func map(account view: WhaleReinMobile.InstanceAccountState) -> InstanceAccountState {
        switch view {
        case .notApplicable: .notApplicable
        case .signedIn: .signedIn
        case .signedOut: .signedOut
        case .unknown: .signedOut
        }
    }

    nonisolated static func map(
        deviceAccess view: WhaleReinMobile.InstanceDeviceAccess
    ) -> InstanceDeviceAccess {
        switch view {
        case .unpaired: .unpaired
        case .ready: .ready
        case .revocationPending: .revocationPending
        case .revoked: .revoked
        case .unavailable: .unavailable
        case .signInRequired: .signInRequired
        case .unknown: .unavailable
        }
    }

    nonisolated static func map(access view: WhaleReinMobile.CloudHostAccess) -> CloudHostAccess {
        switch view {
        case .unavailable: .unavailable
        case .authorized(let online): .authorized(online: online)
        case .eligible(let online): .eligible(online: online)
        }
    }

    nonisolated static func map(deviceState view: WhaleReinMobile.CloudClientDeviceState) -> CloudDeviceState {
        switch view {
        case .active: .active
        case .pending: .pending
        case .revoked: .revoked
        case .unknown: .unknown
        }
    }
}
