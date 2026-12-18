// Cloud sign-in and directory presentation model.
//
// The official hosted page is opened in `ASWebAuthenticationSession`; this
// model never renders credential fields. Core performs the authorization-code
// exchange and owns attempt state, so the model only drives presentation and
// fences callbacks against the AppRuntime activation that created it.

import Foundation
import Observation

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
    /// Host auto-opened or auto-connected by the latest restore/sign-in
    /// directory load. Cold-start restore prefers this over stale shell
    /// last-session/default fallbacks.
    private(set) var autoOpenedHostId: String?
    /// Invalidates in-flight connect and directory work across sign-in,
    /// sign-out, and account-revocation boundaries.
    private var connectionEpoch: UInt64 = 0
    /// Invalidates an in-flight auto-connect when the user asks to see all hosts.
    private var autoConnectGeneration: UInt64 = 0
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

    private func beginConnectionEpoch() {
        connectionEpoch &+= 1
        autoConnectGeneration &+= 1
    }

    private func connectionIsCurrent(epoch: UInt64, account: CloudAccount) -> Bool {
        stillCurrent() && connectionEpoch == epoch && phase.account == account
    }

    // MARK: - Restore

    /// Restores only the locally retained session, then verifies it against
    /// Cloud. A revoked session leaves no signed-in state.
    func restore() async {
        guard phase == .signedOut else { return }
        autoOpenedHostId = nil
        beginConnectionEpoch()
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
            // Verify the retained session before resolving the directory, so a
            // revoked session can never auto-open or auto-connect a computer
            // before Cloud rejects it.
            await verifySession()
            guard phase.isSignedIn else { return }
            await loadDirectory(allowAutoRoute: true)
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
            autoOpenedHostId = nil
            autoConnectingHostName = nil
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
        autoOpenedHostId = nil
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        beginConnectionEpoch()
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
        autoConnectGeneration &+= 1
    }

    func loadDirectory(allowAutoRoute: Bool = false) async {
        guard let account = phase.account else { return }
        let epoch = connectionEpoch
        apply(.directoryStarted)
        do {
            let hosts = try await service.cloudHosts()
            guard stillCurrent(), connectionEpoch == epoch, phase.account == account else { return }
            apply(.directoryLoaded(hosts))
            if allowAutoRoute && !hasAttemptedAutoRoute {
                hasAttemptedAutoRoute = true
                switch Self.landingRoute(for: hosts) {
                case .openAuthorized(let host):
                    autoOpenedHostId = host.hostId
                    onOpenHost?(host.hostId)
                case .autoConnect(let host):
                    let token = autoConnectGeneration
                    autoConnectingHostName = host.displayName.isEmpty ? host.hostId : host.displayName
                    await connect(host, autoRouteToken: token)
                    autoConnectingHostName = nil
                case .showPicker:
                    break
                }
            }
        } catch {
            guard stillCurrent(), connectionEpoch == epoch, phase.account == account else { return }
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
    func connect(_ host: CloudDirectoryHost, autoRouteToken: UInt64? = nil) async {
        guard case .signedIn(let account) = phase,
              host.access == .eligible(online: true)
        else { return }
        guard isConnectingHostId == nil else { return }
        let epoch = connectionEpoch
        apply(.connectStarted(host.hostId))
        do {
            _ = try await service.connectCloud(hostId: host.hostId)
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                apply(.connectFinished)
                return
            }
            await loadDirectory(allowAutoRoute: false)
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                apply(.connectFinished)
                return
            }
            apply(.connectFinished)
            if let autoRouteToken, autoRouteToken != autoConnectGeneration {
                return
            }
            if autoRouteToken != nil {
                autoOpenedHostId = host.hostId
            }
            onOpenHost?(host.hostId)
        } catch {
            guard connectionIsCurrent(epoch: epoch, account: account) else {
                apply(.connectFinished)
                return
            }
            apply(.connectFailed(Self.code(for: error)))
        }
    }

    // MARK: - Sign-out

    /// Marks the locally retained account signed out after a scoped app-session
    /// revocation. Core already owns the pending remote sign-out record, so this
    /// only clears presentation; it never issues a second revocation.
    func markSignedOutLocally(pending: Bool) {
        autoOpenedHostId = nil
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        beginConnectionEpoch()
        apply(.signedOutLocally(pending: pending))
    }

    /// Local sign-out. `logoutPending` records that Cloud could not confirm the
    /// remote revocation; Core retries it on the next account request.
    func signOut() async {
        guard case .signedIn = phase else { return }
        beginConnectionEpoch()
        autoOpenedHostId = nil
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
