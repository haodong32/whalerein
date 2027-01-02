// Shared deterministic Cloud scripting for sign-in / runtime regression tests.
//
// Production consumes Core's generated `CloudSnapshot` directly, so a test no
// longer implements a service protocol. `ScriptedCloud` owns one real
// `AppStateBridge` (a deterministic scenario controller) and installs the
// bridge's DEBUG-only Cloud override seams, exactly like the app does in
// production minus the network: each operation publishes the projection Core
// would have published.

import Foundation
import WhaleReinMobile
@testable import WhaleRein

enum CloudTestFixtures {
    static let account = CloudAccountProfile(
        accountId: "acct-1",
        email: "a@example.com",
        issuer: "issuer",
        subject: "subject",
        workspaceId: "workspace"
    )

    static func host(
        id: String = "host-a",
        access: String = "ready",
        online: Bool = true,
        displayState: CloudHostDisplayState? = nil,
        displayedOnline: Bool? = nil,
        canRemove: Bool? = nil
    ) -> CloudDirectoryHostEntry {
        let eligible = access == "none" || access == "absent" || access == "pending"
        return CloudDirectoryHostEntry(
            hostId: id,
            displayName: "Computer \(id)",
            agentCount: 0,
            connectedClients: 0,
            summaryObservedAtUnixMs: 0,
            summaryStale: false,
            enrolled: !eligible,
            online: online,
            presence: online ? "online" : "offline",
            observation: "observed",
            enrollmentState: eligible ? "eligible" : "enrolled",
            pairingEligible: true,
            deviceAccess: access,
            access: classifiedAccess(for: access, enrolled: !eligible, online: online),
            displayState: displayState ?? (online ? .online : .offline),
            displayedOnline: displayedOnline ?? online,
            canRemove: canRemove ?? !online
        )
    }

    /// The scripted boundary answers with the same classification Core projects.
    /// The real truth table lives in Rust (`CloudHostAccess::classify`); this
    /// mirror only feeds the scripted test boundary.
    private static func classifiedAccess(
        for deviceAccess: String,
        enrolled: Bool,
        online: Bool
    ) -> CloudHostAccess {
        switch deviceAccess {
        case "ready", "granted": .authorized(online: online)
        case "revoked", "revocation_pending", "unavailable": .unavailable
        case "absent", "pending", "none": .eligible(online: online)
        default: enrolled ? .authorized(online: online) : .unavailable
        }
    }

    static func device(
        id: String = "client-a",
        name: String = "iPhone",
        platform: String = "ios",
        state: CloudClientDeviceState = .active,
        isCurrent: Bool = false
    ) -> CloudClientDeviceInfo {
        CloudClientDeviceInfo(
            clientId: id,
            deviceName: name,
            platform: platform,
            state: state == .active ? "active" : (state == .pending ? "pending" : "revoked"),
            createdAt: "2026-12-22T00:00:00Z",
            lastSeenAt: "2026-12-23T00:00:00Z",
            isCurrent: isCurrent,
            stateKind: state
        )
    }

    @MainActor
    static func model(
        _ fake: ScriptedCloud,
        authenticator: (any CloudWebAuthenticator)? = nil
    ) -> CloudSignInModel {
        CloudSignInModel(
            bridge: fake.bridge,
            fence: CloudSignInFence(instanceId: "instance-1", activationGeneration: 0),
            authenticator: authenticator,
            fenceIsCurrent: { true }
        )
    }
}

@MainActor
final class FakeCloudAuthenticator: CloudWebAuthenticator {
    var completion: (@MainActor (URL?, Error?) -> Void)?
    /// Every sheet completion handed to `authenticate`, in attempt order. A
    /// cancelled session can still invoke its completion late, so tests need
    /// the earlier closure after a newer attempt has replaced `completion`.
    private(set) var completions: [@MainActor (URL?, Error?) -> Void] = []
    private(set) var cancelCount = 0

    func authenticate(
        url: URL,
        callbackURLScheme: String,
        ephemeral: Bool,
        completion: @escaping @MainActor (URL?, Error?) -> Void
    ) {
        self.completion = completion
        completions.append(completion)
    }

    func cancel() {
        cancelCount += 1
    }

    func finish(callbackURL: URL? = nil, error: Error? = nil) {
        completion?(callbackURL, error)
    }
}

/// Scripted device-directory read result: the fields Core projects after a
/// successful `CloudDevices` read.
struct ScriptedDeviceDirectory: Equatable {
    let devices: [CloudClientDeviceInfo]
    let limit: UInt32
    let activeCount: UInt32
}

/// Scripted Core Cloud domain over a real scenario bridge.
///
/// Every operation answers with the exact `CloudSnapshot` Core would publish,
/// so the production `CloudSignInModel` exercises its real code path. The
/// DEBUG-only bridge overrides keep the scriptable error/gate behavior the
/// removed service double used to provide.
@MainActor
final class ScriptedCloud {
    let bridge: AppStateBridge

    /// Configured Cloud environment Core resolves from the opened instance.
    var environment = "production"
    /// Set when Core has an open authorization-code attempt.
    var authInProgress = false

    var account: CloudAccountProfile? {
        didSet { if account != nil { authInProgress = false } }
    }
    var refreshAccount: CloudAccountProfile?
    var refreshError: Error?
    var refreshGateEnabled = false
    private(set) var refreshRequestCount = 0

    var logoutPending = false
    var statusError: Error?

    var hosts: [CloudDirectoryHostEntry] = []
    /// Core's directory freshness: set by a completed read, cleared by a
    /// failed read or an account transition.
    var directoryFresh = false
    /// Overrides the landing rule when a test scripts an explicit Core answer.
    var landingOverride: CloudLandingAction?
    /// Computer Core projects as connecting.
    var projectedConnectingHostId: String?
    /// Device-quota connect retry Core holds, when a test scripts one.
    var removalRetry: CloudDeviceRemovalRetry?
    private(set) var lastConnect: CloudConnectOutcome?

    var signOutResult = true
    var signOutError: Error?
    var signOutGateEnabled = false
    private(set) var signOutRequestCount = 0

    var authStartResult: CloudAuthAttemptInfo?
    var authStartGateEnabled = false
    private(set) var authStartRequestCount = 0
    var authCompleteResult: CloudAccountProfile?
    var authCompleteError: Error?
    private(set) var authCompleteRequestCount = 0
    var authCompleteGateEnabled = false
    var authRecoverResult: CloudAccountProfile?
    var authRecoverError: Error?
    private(set) var authRecoverRequestCount = 0
    private(set) var authCancelCount = 0

    var connectError: Error?
    var connectGateEnabled = true
    var promoteOnConnect = true
    var hostsGateEnabled = false
    private(set) var hostsRequestCount = 0
    var hostsError: Error?
    /// BP-137 test-only departure from Core's faithful fence: when set, a
    /// superseded `cloudHosts()` read that fails resumes by throwing to the
    /// shell without mutating Core's projection, so the model's own catch
    /// fence is the only protection. Default false keeps superseded reads
    /// settling as `Ok` like Core's controller.
    var hostsThrowsStaleFailures = false
    private var projectedError: AppError?
    private var projectedErrorScope: CloudErrorScope?
    private(set) var connectHostIds: [String] = []
    var onConnectCloud: ((String) -> Void)?

    var devices: [CloudClientDeviceInfo] = []
    var deviceLimit: UInt32 = 0
    var activeDeviceCount: UInt32 = 0
    var devicesError: Error?
    var devicesGateEnabled = false
    private(set) var devicesRequestCount = 0

    var revokeDeviceError: Error?
    var revokeDeviceGateEnabled = false
    private(set) var revokedDeviceIds: [String] = []
    var onRevokeCloudDevice: ((String) -> Void)?

    var removeHostError: Error?
    private(set) var removedHostIds: [String] = []
    var onRemoveCloudHost: ((String) -> Void)?

    private var devicesContinuations: [(epoch: Int, continuation: CheckedContinuation<Void, Error>)] = []
    private var devicesEpoch = 0
    private var devicesStartedWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var revokeContinuations: [String: CheckedContinuation<Void, Error>] = [:]
    private var revokeStartedWaiters: [(Int, CheckedContinuation<Void, Never>)] = []

    private var connectContinuations: [String: CheckedContinuation<Void, Error>] = [:]
    private var connectStartWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var pendingConnectResults: [String] = []
    private var refreshContinuation: CheckedContinuation<Void, Error>?
    private var refreshStartedContinuation: CheckedContinuation<Void, Never>?
    private var authStartContinuation: CheckedContinuation<CloudAuthAttemptInfo, Error>?
    private var authStartStartedContinuation: CheckedContinuation<Void, Never>?
    private var pendingAuthStart: Result<CloudAuthAttemptInfo, Error>?
    private var authCompleteContinuation: CheckedContinuation<Void, Error>?
    private var authCompleteStartedContinuation: CheckedContinuation<Void, Never>?
    private var pendingAuthCompleteRelease: Result<Void, Error>?
    /// Directory read epoch, mirroring Core's `directory_read` OpFence.
    private var hostsEpoch = 0
    private var hostsContinuations: [(epoch: Int, continuation: CheckedContinuation<Void, Error>)] = []
    private var hostsStartedWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var signOutContinuation: CheckedContinuation<Void, Error>?
    private var pendingSignOut: Result<Void, Error>?
    private var signOutStartWaiters: [(Int, CheckedContinuation<Void, Never>)] = []

    init() {
        bridge = try! AppStateBridge.scenario("conversation.idle-ready")
        installOverrides()
    }

    private var authAttempt: CloudAuthAttemptInfo?

    /// Core's projected Cloud state, modeled from this scripted boundary's
    /// responses. The real landing rule, freshness and retry sequence live in
    /// Rust; this mirror only feeds the scripted Core boundary.
    var projection: CloudSnapshot {
        CloudSnapshot(
            loading: false,
            platform: "ios",
            environment: environment,
            phase: account != nil ? .signedIn : (authInProgress ? .starting : .signedOut),
            authAttempt: authAttempt,
            account: account,
            logoutPending: logoutPending,
            currentSessionId: nil,
            sessions: [],
            directory: hosts,
            directoryFresh: directoryFresh,
            landing: landingOverride ?? Self.landing(for: hosts),
            devices: devices,
            deviceLimit: deviceLimit,
            activeDeviceCount: activeDeviceCount,
            connectingHostId: projectedConnectingHostId,
            lastConnect: lastConnect,
            removalRetry: removalRetry,
            lastRevocationState: nil,
            error: projectedError,
            errorScope: projectedErrorScope
        )
    }

    /// Mirror of Core's one landing rule for the scripted boundary.
    static func landing(for hosts: [CloudDirectoryHostEntry]) -> CloudLandingAction {
        let online = hosts.filter(\.online)
        guard online.count == 1, let sole = online.first else { return .showPicker }
        switch sole.access {
        case .authorized: return .openAuthorized(hostId: sole.hostId)
        case .eligible: return .autoConnect(hostId: sole.hostId)
        case .unavailable: return .showPicker
        }
    }

    // MARK: - Bridge seams

    private func installOverrides() {
        bridge.cloudProjectionOverride = { [weak self] in self?.projection }
        bridge.dispatchInterceptor = { [weak self] action, _ in
            guard let self else { throw ShellError(.unavailable) }
            switch action {
            case .cloudAuthStartFromInstance:
                // Mirror Core's pending-attempt recovery policy: resolve an
                // existing pending attempt before starting a new one.
                if self.authAttempt != nil {
                    do {
                        try await self.cloudAuthRecover()
                        return true
                    } catch {
                        let code = error.coreErrorCode
                        if code == .timeout || code == .unavailable || code == .hostOffline {
                            throw error
                        }
                    }
                }
                self.authAttempt = try await self.cloudAuthStart()
                return true
            case .cloudAuthComplete(let callbackUrl):
                guard let url = URL(string: callbackUrl) else {
                    throw ShellError(.invalidInput)
                }
                try await self.cloudAuthComplete(callbackURL: url)
                return true
            case .cloudAuthRecover:
                try await self.cloudAuthRecover()
                return true
            case .cloudAuthCancel:
                self.authAttempt = nil
                await self.cloudAuthCancel()
                return true
            case .refreshShell:
                try await self.cloudStatus()
                return true
            case .refreshCloudAccount:
                try await self.cloudRefreshStatus()
                return true
            case .cloudSignOut:
                try await self.cloudSignOut()
                return true
            case .cloudDirectory:
                try await self.cloudHosts()
                return true
            case .connectCloud(let hostId):
                try await self.connectCloud(hostId: hostId)
                return true
            case .cloudDevices:
                try await self.cloudDevices()
                return true
            case .cloudRevokeDevice(let clientId):
                try await self.revokeCloudDevice(clientId: clientId)
                return true
            case .cloudRemoveHost(let hostId):
                try await self.removeCloudHost(hostId: hostId)
                return true
            default:
                return false
            }
        }
    }

    /// Model Core's own account reset for an authorization failure.
    private func coreWouldSignOut(_ error: Error) -> Bool {
        let code = error.coreErrorCode
        return code == .unauthorized || code == .authenticationRequired
    }

    private func signOutLocally() {
        account = nil
        logoutPending = false
        hosts = []
        projectedError = nil
        projectedErrorScope = nil
        directoryFresh = false
        devices = []
        deviceLimit = 0
        activeDeviceCount = 0
        projectedConnectingHostId = nil
        removalRetry = nil
    }

    // MARK: - Sign-in

    func cloudAuthStart() async throws -> CloudAuthAttemptInfo {
        authStartRequestCount += 1
        authInProgress = true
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
        authInProgress = false
        throw ShellError(.unavailable)
    }

    func cloudAuthComplete(callbackURL: URL) async throws {
        authCompleteRequestCount += 1
        authInProgress = false
        if authCompleteGateEnabled {
            if let waiter = authCompleteStartedContinuation {
                authCompleteStartedContinuation = nil
                waiter.resume()
            }
            if let pending = pendingAuthCompleteRelease {
                pendingAuthCompleteRelease = nil
                try pending.get()
            } else {
                try await withCheckedThrowingContinuation { continuation in
                    authCompleteContinuation = continuation
                }
            }
        }
        if let authCompleteError {
            // Core attempts immediate recovery for an uncertain exchange outcome
            // and retains the pending attempt if recovery also fails.
            let code = authCompleteError.coreErrorCode
            let uncertain = code == .timeout || code == .unavailable || code == .hostOffline
            if uncertain {
                do {
                    try await cloudAuthRecover()
                    return
                } catch {
                    throw authCompleteError
                }
            }
            authAttempt = nil
            if coreWouldSignOut(authCompleteError) { signOutLocally() }
            throw authCompleteError
        }
        if let authCompleteResult {
            // A completed exchange binds the account, exactly like Core.
            authAttempt = nil
            account = authCompleteResult
            return
        }
        authAttempt = nil
        throw ShellError(.unavailable)
    }

    /// Mirrors Core's lost-response recovery: the pending attempt credential
    /// resolves the account without re-exchanging the authorization code.
    func cloudAuthRecover() async throws {
        authRecoverRequestCount += 1
        if let authRecoverError { throw authRecoverError }
        guard let authRecoverResult else { throw ShellError(.unauthorized) }
        authAttempt = nil
        account = authRecoverResult
    }

    func cloudAuthCancel() async {
        authCancelCount += 1
        authInProgress = false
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

    func releaseAuthStart(result: CloudAuthAttemptInfo? = nil) {
        let value: Result<CloudAuthAttemptInfo, Error>
        if let result {
            value = .success(result)
        } else if let authStartResult {
            value = .success(authStartResult)
        } else {
            value = .failure(ShellError(.unavailable))
        }
        if let continuation = authStartContinuation {
            authStartContinuation = nil
            continuation.resume(with: value)
        } else {
            pendingAuthStart = value
        }
    }

    func waitForAuthCompleteStart() async {
        if authCompleteRequestCount > 0 { return }
        await withCheckedContinuation { continuation in
            if authCompleteRequestCount > 0 {
                continuation.resume()
            } else {
                authCompleteStartedContinuation = continuation
            }
        }
    }

    func releaseAuthComplete(result: Result<Void, Error> = .success(())) {
        if let continuation = authCompleteContinuation {
            authCompleteContinuation = nil
            continuation.resume(with: result)
        } else {
            pendingAuthCompleteRelease = result
        }
    }

    // MARK: - Account status

    func cloudStatus() async throws {
        if let statusError {
            if coreWouldSignOut(statusError) { signOutLocally() }
            throw statusError
        }
    }

    func cloudRefreshStatus() async throws {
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
        if let refreshError {
            if coreWouldSignOut(refreshError) { signOutLocally() }
            throw refreshError
        }
        if let refreshAccount {
            account = refreshAccount
            return
        }
        if account != nil { return }
        throw ShellError(.unavailable)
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
        } else if refreshAccount != nil {
            continuation.resume()
        } else if account != nil {
            continuation.resume()
        } else {
            continuation.resume(throwing: ShellError(.unavailable))
        }
    }

    func cloudSignOut() async throws {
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
                return
            }
            try await withCheckedThrowingContinuation { continuation in
                signOutContinuation = continuation
            }
        }
        if let signOutError {
            if coreWouldSignOut(signOutError) { signOutLocally() }
            throw signOutError
        }
        // A completed sign-out clears the local account even when Cloud still
        // has to confirm the remote revocation (`logoutPending`).
        let pending = !signOutResult
        signOutLocally()
        logoutPending = pending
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

    // MARK: - Directory

    func cloudHosts() async throws {
        hostsRequestCount += 1
        hostsEpoch += 1
        let epoch = hostsEpoch
        let started = hostsStartedWaiters.filter { $0.0 <= hostsRequestCount }
        hostsStartedWaiters.removeAll { $0.0 <= hostsRequestCount }
        for (_, waiter) in started {
            waiter.resume()
        }
        if hostsGateEnabled {
            try await withCheckedThrowingContinuation { continuation in
                hostsContinuations.append((epoch: epoch, continuation: continuation))
            }
            return
        }
        if let hostsError {
            if coreWouldSignOut(hostsError) {
                signOutLocally()
            } else {
                directoryFresh = false
                projectedError = AppError(
                    code: hostsError.coreErrorCode,
                    retryable: false
                )
                projectedErrorScope = .directory
            }
            throw hostsError
        }
        projectedError = nil
        projectedErrorScope = nil
        directoryFresh = true
    }

    func waitForHostsRequest(_ count: Int) async {
        guard hostsRequestCount < count else { return }
        await withCheckedContinuation { continuation in
            hostsStartedWaiters.append((count, continuation))
        }
    }

    func releaseHosts(
        _ index: Int,
        with result: Result<[CloudDirectoryHostEntry], Error>
    ) {
        guard hostsContinuations.indices.contains(index) else { return }
        let entry = hostsContinuations.remove(at: index)
        // Mirror Core's directory read fence: only the latest read updates the
        // retained directory, freshness or scoped failure. A superseded read's
        // commit is skipped, and the controller settles it as `Ok` without
        // touching the projection.
        guard entry.epoch == hostsEpoch else {
            if hostsThrowsStaleFailures, case .failure(let error) = result {
                // stale failures thrown past Core's projection mutation
                // reach the shell's catch path, exercising its fence without
                // touching the newer read's projection.
                entry.continuation.resume(throwing: error)
            } else {
                entry.continuation.resume()
            }
            return
        }
        switch result {
        case .success(let entries):
            hosts = entries
            directoryFresh = true
            projectedError = nil
            projectedErrorScope = nil
            entry.continuation.resume()
        case .failure(let error):
            if coreWouldSignOut(error) {
                signOutLocally()
            } else {
                directoryFresh = false
                projectedError = AppError(code: error.coreErrorCode, retryable: false)
                projectedErrorScope = .directory
            }
            entry.continuation.resume(throwing: error)
        }
    }

    /// Seed the projection Core publishes after a directory failure recorded
    /// outside a model-dispatched read (for example a pushed projection that
    /// retains the scoped failure): rows stay visible but stale.
    func recordDirectoryFailure(_ error: Error) {
        if coreWouldSignOut(error) {
            signOutLocally()
        } else {
            directoryFresh = false
            projectedError = AppError(code: error.coreErrorCode, retryable: false)
            projectedErrorScope = .directory
        }
    }

    func connectCloud(hostId: String) async throws {
        connectHostIds.append(hostId)
        onConnectCloud?(hostId)
        let started = connectStartWaiters.filter { $0.0 <= connectHostIds.count }
        connectStartWaiters.removeAll { $0.0 <= connectHostIds.count }
        for (_, waiter) in started {
            waiter.resume()
        }
        if let connectError {
            projectedConnectingHostId = nil
            if connectError.coreErrorCode == .deviceQuotaExceeded {
                removalRetry = CloudDeviceRemovalRetry(hostId: hostId, state: .waiting)
            }
            if coreWouldSignOut(connectError) { signOutLocally() }
            throw connectError
        }
        if !connectGateEnabled {
            applyConnect(hostId: hostId)
            return
        }
        if !pendingConnectResults.isEmpty {
            pendingConnectResults.removeFirst()
            applyConnect(hostId: hostId)
            return
        }
        try await withCheckedThrowingContinuation { continuation in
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
        if let continuation = connectContinuations.removeValue(forKey: resolvedHostId) {
            applyConnect(hostId: resolvedHostId)
            continuation.resume()
        } else {
            pendingConnectResults.append(resolvedHostId)
        }
    }

    /// Model Core's post-connect directory refresh: the confirmed grant turns
    /// the row authorized, so the landing rule now answers `openAuthorized`.
    private func applyConnect(hostId: String) {
        projectedConnectingHostId = nil
        removalRetry = nil
        // Core's landing rule is recomputed over the refreshed directory; a
        // scripted landing is only the pre-connect answer.
        landingOverride = nil
        lastConnect = CloudConnectOutcome(
            operationId: nil,
            hostId: hostId,
            deviceId: "device-1",
            fingerprint: "fingerprint-1"
        )
        if promoteOnConnect {
            hosts = hosts.map { host in
                guard host.hostId == hostId else { return host }
                return CloudDirectoryHostEntry(
                    hostId: host.hostId,
                    displayName: host.displayName,
                    agentCount: host.agentCount,
                    connectedClients: host.connectedClients,
                    summaryObservedAtUnixMs: host.summaryObservedAtUnixMs,
                    summaryStale: host.summaryStale,
                    enrolled: true,
                    online: host.online,
                    presence: host.presence,
                    observation: host.observation,
                    enrollmentState: "enrolled",
                    pairingEligible: host.pairingEligible,
                    deviceAccess: "granted",
                    access: .authorized(online: host.online),
                    displayState: host.online ? .online : .offline,
                    displayedOnline: host.online,
                    canRemove: !host.online
                )
            }
        }
        directoryFresh = true
    }

    // MARK: - Signed-in device directory and offline host removal

    func cloudDevices() async throws {
        devicesRequestCount += 1
        devicesEpoch += 1
        let epoch = devicesEpoch
        if projectedErrorScope == .devices {
            projectedError = nil
            projectedErrorScope = nil
        }
        let started = devicesStartedWaiters.filter { $0.0 <= devicesRequestCount }
        devicesStartedWaiters.removeAll { $0.0 <= devicesRequestCount }
        for (_, waiter) in started {
            waiter.resume()
        }
        if devicesGateEnabled {
            try await withCheckedThrowingContinuation { continuation in
                devicesContinuations.append((epoch: epoch, continuation: continuation))
            }
            return
        }
        if let devicesError {
            if coreWouldSignOut(devicesError) {
                signOutLocally()
            } else {
                projectedError = AppError(code: devicesError.coreErrorCode, retryable: false)
                projectedErrorScope = .devices
            }
            throw devicesError
        }
    }

    func waitForDevicesRequest(_ count: Int) async {
        guard devicesRequestCount < count else { return }
        await withCheckedContinuation { continuation in
            devicesStartedWaiters.append((count, continuation))
        }
    }

    func releaseDevices(
        _ index: Int,
        with result: Result<ScriptedDeviceDirectory, Error>
    ) {
        guard devicesContinuations.indices.contains(index) else { return }
        let entry = devicesContinuations.remove(at: index)
        // Mirror Core's devices_read OpFence: only the latest read updates the
        // projected device list or scoped failure.
        if entry.epoch == devicesEpoch {
            switch result {
            case .success(let directory):
                devices = directory.devices
                deviceLimit = directory.limit
                activeDeviceCount = directory.activeCount
                if projectedErrorScope == .devices {
                    projectedError = nil
                    projectedErrorScope = nil
                }
            case .failure(let error):
                if coreWouldSignOut(error) {
                    signOutLocally()
                } else {
                    projectedError = AppError(code: error.coreErrorCode, retryable: false)
                    projectedErrorScope = .devices
                }
            }
        }
        entry.continuation.resume(with: result.map { _ in () })
    }

    func revokeCloudDevice(clientId: String) async throws {
        revokedDeviceIds.append(clientId)
        if projectedErrorScope == .devices {
            projectedError = nil
            projectedErrorScope = nil
        }
        let started = revokeStartedWaiters.filter { $0.0 <= revokedDeviceIds.count }
        revokeStartedWaiters.removeAll { $0.0 <= revokedDeviceIds.count }
        for (_, waiter) in started {
            waiter.resume()
        }
        if revokeDeviceGateEnabled {
            try await withCheckedThrowingContinuation { continuation in
                revokeContinuations[clientId] = continuation
            }
        }
        if let revokeDeviceError {
            if coreWouldSignOut(revokeDeviceError) {
                signOutLocally()
            } else {
                projectedError = AppError(code: revokeDeviceError.coreErrorCode, retryable: false)
                projectedErrorScope = .devices
            }
            throw revokeDeviceError
        }
        devicesEpoch += 1
        devices.removeAll { $0.clientId == clientId }
        activeDeviceCount = UInt32(devices.filter(\.isActive).count)
        onRevokeCloudDevice?(clientId)
        // Core retries a held device-quota connect inside the confirmed
        // removal. Model that so the scripted boundary matches the real
        // sequence.
        if let retry = removalRetry {
            removalRetry = nil
            connectHostIds.append(retry.hostId)
            applyConnect(hostId: retry.hostId)
        }
    }

    func waitForRevokeStart(count: Int = 1) async {
        guard revokedDeviceIds.count < count else { return }
        await withCheckedContinuation { continuation in
            revokeStartedWaiters.append((count, continuation))
        }
    }

    func releaseRevoke(result: Result<Void, Error> = .success(())) {
        let clientId = revokedDeviceIds.last ?? "client-a"
        guard let continuation = revokeContinuations.removeValue(forKey: clientId) else {
            return
        }
        continuation.resume(with: result)
    }

    func removeCloudHost(hostId: String) async throws {
        removedHostIds.append(hostId)
        if let removeHostError { throw removeHostError }
        hosts.removeAll { $0.hostId == hostId }
        directoryFresh = true
        onRemoveCloudHost?(hostId)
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
    bridge.shellInstanceDirectory = directory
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
