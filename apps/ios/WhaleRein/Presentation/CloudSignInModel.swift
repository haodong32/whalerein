// Cloud sign-in and directory presentation model.
//
// The official hosted page is opened in `ASWebAuthenticationSession`; this
// model never renders credential fields. Core performs the authorization-code
// exchange and owns attempt state, so the model only drives presentation and
// fences callbacks against the AppRuntime activation that created it.

import Foundation
import Observation

/// The activation a Cloud model belongs to. A callback that arrives after an
/// instance switch no longer matches and is discarded.
struct CloudSignInFence: Equatable, Sendable {
    let instanceId: String
    let activationGeneration: UInt64
}

enum CloudSignInPhase: Equatable, Sendable {
    case signedOut
    case restoring
    case starting
    case authorizing
    case completing
    case signedIn(CloudAccount)

    var account: CloudAccount? {
        if case .signedIn(let account) = self { return account }
        return nil
    }

    var isSignedIn: Bool { account != nil }
}

/// Directory presentation states. `unavailable` is a failed read, never an
/// empty account.
enum CloudDirectoryState: Equatable, Sendable {
    case idle
    case loading
    case empty
    case loaded([CloudDirectoryHost])
    case unavailable(AppErrorCode)

    var hosts: [CloudDirectoryHost] {
        if case .loaded(let hosts) = self { return hosts }
        return []
    }
}

/// Automatic landing decision after Cloud directory loads.
enum CloudLandingRoute: Equatable, Sendable {
    case openAuthorized(CloudDirectoryHost)
    case autoConnect(CloudDirectoryHost)
    case showPicker
}

@MainActor
@Observable
final class CloudSignInModel {
    let fence: CloudSignInFence
    private let service: any CloudAccountService
    private let authenticator: any CloudWebAuthenticator
    /// AppRuntime supplies the live activation check. Tests can flip it to model
    /// a switch that happened while the system sheet was open.
    private let fenceIsCurrent: @MainActor () -> Bool

    /// Called only after Core confirmed the computer grant (or for an already
    /// authorized computer). It must never run for an eligible row alone.
    var onOpenHost: ((String) -> Void)?
    /// Called after a local sign-out or a confirmed remote revocation.
    var onSignedOut: (() -> Void)?

    private(set) var state = CloudState()

    var phase: CloudSignInPhase { state.phase }
    var directory: CloudDirectoryState { state.directory }
    var errorCode: AppErrorCode? { state.errorCode }
    var logoutPending: Bool { state.logoutPending }
    var isAuthPresented: Bool { state.authPresented }
    var wasCancelled: Bool { state.wasCancelled }

    private func apply(_ event: CloudEvent) {
        state = CloudReduce.reduce(state, event)
    }
    /// Set by an explicit local sign-out so the next primary sign-in opens a
    /// clean provider sheet instead of resuming the previous account.

    var isConnectingHostId: String? { state.connectingHostId }
    /// Non-nil while automatically connecting the sole online host right after sign-in.
    private(set) var autoConnectingHostName: String?
    /// Guards auto-routing so a failed auto-connect falls back to the picker without looping.
    private var hasAttemptedAutoRoute = false
    /// True while the system sheet owns the attempt. A completion that races a
    /// local cancellation is ignored rather than completing the old attempt.
    private var isAuthenticationActive = false

    init(
        service: any CloudAccountService,
        fence: CloudSignInFence,
        authenticator: (any CloudWebAuthenticator)? = nil,
        fenceIsCurrent: @escaping @MainActor () -> Bool = { true }
    ) {
        self.service = service
        self.fence = fence
        self.authenticator = authenticator ?? WebAuthenticationSessionRunner()
        self.fenceIsCurrent = fenceIsCurrent
    }

    var account: CloudAccount? { phase.account }
    var isBusy: Bool {
        switch phase {
        case .starting, .authorizing, .completing, .restoring:
            return true
        case .signedOut, .signedIn:
            return false
        }
    }

    private func stillCurrent() -> Bool {
        fenceIsCurrent()
    }

    // MARK: - Restore

    /// Restores only the locally retained session, then verifies it against
    /// Cloud. A revoked session leaves no signed-in state.
    func restore() async {
        guard phase == .signedOut else { return }
        // A retry after an unavailable Keychain must clear the previous failure;
        // otherwise a successfully restored account would still render the old
        // error guidance.
        state.errorCode = nil
        apply(.restoreStarted)
        do {
            let status = try await service.cloudStatus()
            guard stillCurrent() else { return }
            state.errorCode = nil
            apply(.restored(account: status.account, logoutPending: status.logoutPending))
            guard status.account != nil else { return }
            await loadDirectory(allowAutoRoute: true)
            await verifySession()
        } catch {
            guard stillCurrent() else { return }
            apply(.restoreFailed(Self.code(for: error)))
        }
    }

    /// Explicit refresh of the directory. Never changes the signed-in account.
    func refreshDirectory() async {
        await loadDirectory()
    }

    /// Verifies the retained session against Cloud. Offline failures keep the
    /// local session; an authorization failure exits it.
    func verifySession() async {
        guard case .signedIn = phase else { return }
        do {
            let account = try await service.cloudRefreshStatus()
            guard stillCurrent() else { return }
            apply(.sessionVerified(account))
        } catch {
            let code = Self.code(for: error)
            guard code == .security || code == .revoked else { return }
            guard stillCurrent() else { return }
            apply(.sessionRevoked)
            onSignedOut?()
        }
    }

    // MARK: - Sign-in

    /// Every sign-in starts from a clean system sheet. There is one signed-out
    /// state, one button, and no silent reuse of the provider's previous
    /// account.
    func signIn() async {
        guard !isBusy, phase == .signedOut else { return }
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        apply(.signInStarted)
        do {
            let attempt = try await service.cloudAuthStart()
            guard stillCurrent() else {
                await service.cloudAuthCancel()
                return
            }
            apply(.authorizing)
            isAuthenticationActive = true
            authenticator.authenticate(
                url: attempt.url,
                callbackURLScheme: CloudSignInModel.callbackScheme,
                ephemeral: true
            ) { [weak self] callbackURL, error in
                Task { @MainActor [weak self] in
                    await self?.authenticationDidFinish(callbackURL: callbackURL, error: error)
                }
            }
        } catch {
            guard stillCurrent() else { return }
            apply(.signInFailed(Self.code(for: error)))
        }
    }

    /// Cancels an in-flight system sheet and the Core attempt.
    func cancelSignIn() async {
        isAuthenticationActive = false
        authenticator.cancel()
        apply(.authSheetDismissed)
        await service.cloudAuthCancel()
        guard !phase.isSignedIn else { return }
        apply(.signInCancelled)
    }

    /// App-level deep-link entry. `ASWebAuthenticationSession` normally invokes
    /// the completion handler directly; this path exists for a callback that
    /// arrives through the app URL handler. A callback for an unrelated link or
    /// a replaced activation is ignored.
    func receiveCallback(_ url: URL) async {
        guard Self.isCloudCallback(url) else { return }
        guard stillCurrent() else { return }
        switch phase {
        case .authorizing, .completing, .starting:
            await complete(callbackURL: url)
        case .signedOut, .restoring, .signedIn:
            // A replayed or late callback can never disturb a current session.
            return
        }
    }

    private func authenticationDidFinish(callbackURL: URL?, error: Error?) async {
        guard isAuthenticationActive else { return }
        isAuthenticationActive = false
        apply(.authSheetDismissed)
        guard stillCurrent() else { return }
        if let error {
            await service.cloudAuthCancel()
            if cloudAuthenticationWasCancelled(error) {
                apply(.signInCancelled)
            } else {
                apply(.signInFailed(.unavailable))
            }
            return
        }
        guard let callbackURL, Self.isCloudCallback(callbackURL) else {
            await service.cloudAuthCancel()
            apply(.signInFailed(.security))
            return
        }
        await complete(callbackURL: callbackURL)
    }

    private func complete(callbackURL: URL) async {
        apply(.completionStarted)
        do {
            let account = try await service.cloudAuthComplete(callbackURL: callbackURL)
            guard stillCurrent() else { return }
            apply(.completed(account))
            await loadDirectory(allowAutoRoute: true)
        } catch {
            guard stillCurrent() else { return }
            apply(.completionFailed(Self.code(for: error)))
        }
    }

    // MARK: - Directory

    static func isHostOnline(_ host: CloudDirectoryHost) -> Bool {
        switch host.access {
        case .authorized(let online), .eligible(let online):
            return online
        case .unavailable:
            return false
        }
    }

    static func landingRoute(for hosts: [CloudDirectoryHost]) -> CloudLandingRoute {
        let onlineHosts = hosts.filter(isHostOnline)
        guard onlineHosts.count == 1, let sole = onlineHosts.first else {
            return .showPicker
        }
        switch sole.access {
        case .authorized:
            return .openAuthorized(sole)
        case .eligible(online: true):
            return .autoConnect(sole)
        case .eligible, .unavailable:
            return .showPicker
        }
    }

    func showAllHosts() {
        autoConnectingHostName = nil
    }

    func loadDirectory(allowAutoRoute: Bool = false) async {
        guard case .signedIn = phase else { return }
        apply(.directoryStarted)
        do {
            let hosts = try await service.cloudHosts()
            guard stillCurrent() else { return }
            apply(.directoryLoaded(hosts))
            if allowAutoRoute && !hasAttemptedAutoRoute {
                hasAttemptedAutoRoute = true
                switch Self.landingRoute(for: hosts) {
                case .openAuthorized(let host):
                    onOpenHost?(host.hostId)
                case .autoConnect(let host):
                    autoConnectingHostName = host.displayName.isEmpty ? host.hostId : host.displayName
                    await connect(host)
                    autoConnectingHostName = nil
                case .showPicker:
                    break
                }
            }
        } catch {
            guard stillCurrent() else { return }
            apply(.directoryFailed(Self.code(for: error)))
        }
    }

    /// Opens an authorized computer. An eligible or unavailable row never calls
    /// the open callback; connecting is a separate Core-confirmed action.
    func openHost(_ host: CloudDirectoryHost) {
        guard case .signedIn = phase, case .authorized = host.access else { return }
        onOpenHost?(host.hostId)
    }

    /// Connects an eligible computer through Core and opens it as soon as Core
    /// confirms enrollment and the device grant.
    func connect(_ host: CloudDirectoryHost) async {
        guard case .signedIn = phase, host.access == .eligible(online: true) else { return }
        guard isConnectingHostId == nil else { return }
        apply(.connectStarted(host.hostId))
        do {
            _ = try await service.connectCloud(hostId: host.hostId)
            guard stillCurrent() else {
                apply(.connectFinished)
                return
            }
            await loadDirectory(allowAutoRoute: false)
            apply(.connectFinished)
            onOpenHost?(host.hostId)
        } catch {
            apply(.connectFailed(Self.code(for: error)))
            guard stillCurrent() else { return }
        }
    }

    // MARK: - Sign-out

    /// Marks the locally retained account signed out after a scoped app-session
    /// revocation. Core already owns the pending remote sign-out record, so this
    /// only clears presentation; it never issues a second revocation.
    func markSignedOutLocally(pending: Bool) {
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        apply(.signedOutLocally(pending: pending))
    }

    /// Local sign-out. `logoutPending` records that Cloud could not confirm the
    /// remote revocation; Core retries it on the next account request.
    func signOut() async {
        guard case .signedIn = phase else { return }
        do {
            let complete = try await service.cloudSignOut()
            guard stillCurrent() else { return }
            hasAttemptedAutoRoute = false
            autoConnectingHostName = nil
            apply(.signedOut(pending: !complete))
            onSignedOut?()
        } catch {
            guard stillCurrent() else { return }
            apply(.errorRaised(Self.code(for: error)))
        }
    }

    // MARK: - Helpers

    static let callbackScheme = "whalerein"

    static func isCloudCallback(_ url: URL) -> Bool {
        url.scheme?.lowercased() == callbackScheme
            && url.host?.lowercased() == "auth"
            && url.path == "/callback"
    }

    private static func code(for error: Error) -> AppErrorCode {
        (error as? SessionServiceError)?.code ?? .internalError
    }
}

// MARK: - Screen state (platform UI flow)

struct CloudState: Equatable, Sendable {
    var phase: CloudSignInPhase = .signedOut
    var directory: CloudDirectoryState = .idle
    var errorCode: AppErrorCode?
    /// Core could not confirm the remote sign-out; it retries on the next call.
    var logoutPending = false
    /// The system authentication sheet is on screen.
    var authPresented = false
    /// The last attempt ended because the user cancelled the sheet.
    var wasCancelled = false
    /// The computer currently being connected through Core.
    var connectingHostId: String?

    var account: CloudAccount? { phase.account }
    var isSignedIn: Bool { phase.isSignedIn }
}

enum CloudEvent: Equatable, Sendable {
    case restoreStarted
    case restored(account: CloudAccount?, logoutPending: Bool)
    case restoreFailed(AppErrorCode)

    case signInStarted
    case authorizing
    case authSheetPresented
    case authSheetDismissed
    case signInCancelled
    case signInFailed(AppErrorCode)

    case completionStarted
    case completed(CloudAccount)
    case completionFailed(AppErrorCode)

    case directoryStarted
    case directoryLoaded([CloudDirectoryHost])
    case directoryFailed(AppErrorCode)

    case connectStarted(String)
    case connectFinished
    case connectFailed(AppErrorCode)

    case sessionVerified(CloudAccount)
    case sessionRevoked
    case signedOut(pending: Bool)
    case signedOutLocally(pending: Bool)
    case errorRaised(AppErrorCode)
}

enum CloudReduce {
    static func reduce(_ state: CloudState, _ event: CloudEvent) -> CloudState {
        var state = state
        switch event {
        case .restoreStarted:
            guard state.phase == .signedOut else { break }
            state.phase = .restoring

        case .restored(let account, let pending):
            state.logoutPending = pending
            state.phase = account.map(CloudSignInPhase.signedIn) ?? .signedOut
            if account == nil { state.directory = .idle }

        case .restoreFailed(let code):
            state.phase = .signedOut
            state.directory = .idle
            state.errorCode = code

        case .signInStarted:
            state.errorCode = nil
            state.wasCancelled = false
            state.phase = .starting

        case .authorizing:
            state.phase = .authorizing
            state.authPresented = true

        case .authSheetPresented:
            state.authPresented = true

        case .authSheetDismissed:
            state.authPresented = false

        case .signInCancelled:
            state.phase = .signedOut
            state.authPresented = false
            state.wasCancelled = true
            state.errorCode = nil

        case .signInFailed(let code):
            state.phase = .signedOut
            state.authPresented = false
            state.errorCode = code

        case .completionStarted:
            state.phase = .completing

        case .completed(let account):
            state.phase = .signedIn(account)
            state.logoutPending = false
            state.errorCode = nil

        case .completionFailed(let code):
            state.phase = .signedOut
            state.directory = .idle
            state.errorCode = code

        case .directoryStarted:
            guard state.phase.isSignedIn else { break }
            state.directory = .loading

        case .directoryLoaded(let hosts):
            state.directory = hosts.isEmpty ? .empty : .loaded(hosts)

        case .directoryFailed(let code):
            state.directory = .unavailable(code)

        case .connectStarted(let hostId):
            guard state.phase.isSignedIn, state.connectingHostId == nil else { break }
            state.connectingHostId = hostId
            state.errorCode = nil

        case .connectFinished:
            state.connectingHostId = nil

        case .connectFailed(let code):
            state.connectingHostId = nil
            state.errorCode = code

        case .sessionVerified(let account):
            guard state.phase.isSignedIn else { break }
            state.phase = .signedIn(account)

        case .sessionRevoked:
            state.logoutPending = true
            state.phase = .signedOut
            state.directory = .idle
            state.errorCode = .revoked

        case .errorRaised(let code):
            state.errorCode = code

        case .signedOut(let pending), .signedOutLocally(let pending):
            state.logoutPending = pending
            state.phase = .signedOut
            state.directory = .idle
            state.errorCode = nil
        }
        return state
    }
}
