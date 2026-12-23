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
    let service: any CloudAccountService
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
    var directoryErrorKey: L10nKey? {
        errorCode.map { L10nKey.errorKey(for: $0) }
    }
    var logoutPending: Bool { state.logoutPending }
    var isAuthPresented: Bool { state.authPresented }
    var wasCancelled: Bool { state.wasCancelled }
    var isRefreshingDirectory: Bool { state.directoryRefreshing }
    /// The visible directory rows come from the last successful read. A failed
    /// refresh retains them for context, but open/connect must not act on them.
    var isDirectoryFresh: Bool { state.directoryFresh }

    func apply(_ event: CloudEvent) {
        state = CloudReduce.reduce(state, event)
    }
    /// Set by an explicit local sign-out so the next primary sign-in opens a
    /// clean provider sheet instead of resuming the previous account.

    var isConnectingHostId: String? { state.connectingHostId }
    /// Host auto-opened or auto-connected by the latest restore/sign-in
    /// directory load. Cold-start restore prefers this over stale shell
    /// last-session/default fallbacks.
    var autoOpenedHostId: String?
    /// Invalidates in-flight connect and directory work across sign-in,
    /// sign-out, and account-revocation boundaries.
    var connectionEpoch: UInt64 = 0
    /// Only the newest directory read may publish its loading, data or error
    /// state. A superseded read returning late must not overwrite it.
    var directoryGeneration: UInt64 = 0
    /// Only the newest signed-in device read may publish its list, loading or
    /// error state. Revocation-triggered refreshes share this fence with plain
    /// refreshes so a slow pre-revoke list cannot resurrect a revoked device.
    var devicesGeneration: UInt64 = 0
    /// Invalidates an in-flight auto-connect when the user asks to see all hosts.
    var autoConnectGeneration: UInt64 = 0
    /// Invalidates a pending connect's open callback after an explicit open.
    var hostOpenGeneration: UInt64 = 0
    /// Non-nil while automatically connecting the sole online host right after sign-in.
    var autoConnectingHostName: String?
    /// Guards auto-routing so a failed auto-connect falls back to the picker without looping.
    var hasAttemptedAutoRoute = false
    /// True while the system sheet owns the attempt. A completion that races a
    /// local cancellation is ignored rather than completing the old attempt.
    private var isAuthenticationActive = false
    /// OAuth state of the currently authorizing attempt; app-URL callbacks must
    /// match it instead of completing a newer attempt.
    private var activeCallbackState: String?
    var isSigningOut = false
    /// Last local sign-out failure. Kept separate from `state.errorCode` so a
    /// directory/connect error is not presented as a sign-out error.
    private(set) var signOutErrorCode: AppErrorCode?
    var signOutErrorKey: L10nKey? {
        signOutErrorCode.map { L10nKey.errorKey(for: $0, surface: .cloudService) }
    }

    /// Registered client devices in the signed-in Cloud workspace.
    var devices: [CloudClientDevice] = []
    var deviceLimit: UInt32 = 0
    var activeDeviceCount: UInt32 = 0
    var isLoadingDevices = false
    var revokingDeviceId: String?
    var devicesErrorCode: AppErrorCode?
    /// The signed-in device read never talks to a Host; render Cloud wording
    /// (reachability, ended session) instead of the shared Host mapping.
    var devicesErrorKey: L10nKey? {
        devicesErrorCode.map { L10nKey.errorKey(for: $0, surface: .cloudService) }
    }
    var isPresentingDevicesSheet = false
    var pendingConnectHostAfterDeviceRemoval: CloudDirectoryHost?
    var removingHostId: String?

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

    func stillCurrent() -> Bool {
        fenceIsCurrent()
    }

    func beginConnectionEpoch() {
        connectionEpoch &+= 1
        autoConnectGeneration &+= 1
        directoryGeneration &+= 1
    }

    func connectionIsCurrent(epoch: UInt64, account: CloudAccount) -> Bool {
        stillCurrent() && connectionEpoch == epoch && phase.account == account
    }

    // MARK: - Restore

    /// Restores only the locally retained session, then verifies it against
    /// Cloud. A revoked session leaves no signed-in state.
    ///
    /// `allowAutoRoute` gates the landing decision after the directory loads.
    /// Launch/sign-in restores auto-open or auto-connect a sole online Host;
    /// recovery after a local identity reset passes `false` so the user picks
    /// the computer to connect again instead of retrying the connect that just
    /// hit the revocation.
    func restore(allowAutoRoute: Bool = true) async {
        guard phase == .signedOut else { return }
        signOutErrorCode = nil
        autoOpenedHostId = nil
        beginConnectionEpoch()
        let epoch = connectionEpoch
        // A retry after an unavailable Keychain must clear the previous failure;
        // otherwise a successfully restored account would still render the old
        // error guidance.
        state.errorCode = nil
        apply(.restoreStarted)
        do {
            let status = try await service.cloudStatus()
            guard stillCurrent(), connectionEpoch == epoch else { return }
            state.errorCode = nil
            apply(.restored(account: status.account, logoutPending: status.logoutPending))
            guard status.account != nil else { return }
            // Verify the retained session before resolving the directory, so a
            // revoked session can never auto-open or auto-connect a computer
            // before Cloud rejects it.
            await verifySession()
            guard stillCurrent(), connectionEpoch == epoch, phase.isSignedIn else { return }
            await loadDirectory(allowAutoRoute: allowAutoRoute)
        } catch {
            guard stillCurrent(), connectionEpoch == epoch else { return }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                apply(.sessionRevoked)
                onSignedOut?()
            } else {
                apply(.restoreFailed(code))
            }
        }
    }

    /// Recovery after a local identity reset on a Cloud installation.
    ///
    /// Core's `ForgetLocalDevice` clears pairing and the revoked block while
    /// keeping the Cloud account signed in. The model must drop any stale
    /// signed-in directory, revoked error or pending sign-out presentation and
    /// restore the retained account from Core. The directory loads without
    /// auto-routing (see `restore(allowAutoRoute:)`).
    func resumeAfterDeviceReset() async {
        resetSessionTransientState(cancelAuth: true, advanceEpoch: true)
        apply(.signedOutLocally(pending: false))
        await restore(allowAutoRoute: false)
    }

    /// Reset the transient state a shell-seeded cold-start restore owns.
    ///
    /// Returns false when the model already owns a phase (an explicit sign-in or
    /// restore is in flight); the shell projection must never overwrite it.
    func prepareForShellRestore() -> Bool {
        guard phase == .signedOut, !isSigningOut else { return false }
        signOutErrorCode = nil
        autoOpenedHostId = nil
        hasAttemptedAutoRoute = false
        activeCallbackState = nil
        isAuthenticationActive = false
        state.errorCode = nil
        beginConnectionEpoch()
        return true
    }

    /// Explicit refresh of the directory. Never changes the signed-in account.
    func refreshDirectory() async {
        await loadDirectory()
    }

    /// Verifies the retained session against Cloud. Offline failures keep the
    /// local session; an authorization failure exits it.
    func verifySession() async {
        guard case .signedIn(let currentAccount) = phase else { return }
        let epoch = connectionEpoch
        do {
            let account = try await service.cloudRefreshStatus()
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  phase.account == currentAccount
            else { return }
            apply(.sessionVerified(account))
        } catch {
            let code = Self.code(for: error)
            guard Self.isAuthorizationFailure(code) else { return }
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  phase.account == currentAccount
            else { return }
            endAuthorizedSession()
        }
    }

    // MARK: - Sign-in

    /// Every sign-in starts from a clean system sheet. There is one signed-out
    /// state, one button, and no silent reuse of the provider's previous
    /// account.
    func signIn() async {
        guard !isBusy, phase == .signedOut else { return }
        signOutErrorCode = nil
        autoOpenedHostId = nil
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        activeCallbackState = nil
        resetDeviceManagementState()
        beginConnectionEpoch()
        let epoch = connectionEpoch
        apply(.signInStarted)
        do {
            let attempt = try await service.cloudAuthStart()
            guard stillCurrent(), connectionEpoch == epoch, phase == .starting else {
                if phase == .signedOut {
                    await service.cloudAuthCancel()
                }
                return
            }
            guard let callbackState = Self.callbackState(attempt.url) else {
                await service.cloudAuthCancel()
                guard stillCurrent(), connectionEpoch == epoch, phase == .starting else {
                    return
                }
                apply(.signInFailed(.security))
                return
            }
            activeCallbackState = callbackState
            apply(.authorizing)
            isAuthenticationActive = true
            authenticator.authenticate(
                url: attempt.url,
                callbackURLScheme: CloudSignInModel.callbackScheme,
                ephemeral: true
            ) { [weak self] callbackURL, error in
                Task { @MainActor [weak self] in
                    await self?.authenticationDidFinish(
                        callbackURL: callbackURL,
                        error: error,
                        epoch: epoch
                    )
                }
            }
        } catch {
            guard stillCurrent(), connectionEpoch == epoch, phase == .starting else { return }
            apply(.signInFailed(Self.code(for: error)))
        }
    }

    /// Cancels an in-flight system sheet and the Core attempt.
    func cancelSignIn() async {
        guard !phase.isSignedIn else { return }
        isAuthenticationActive = false
        activeCallbackState = nil
        authenticator.cancel()
        beginConnectionEpoch()
        let epoch = connectionEpoch
        apply(.authSheetDismissed)
        await service.cloudAuthCancel()
        guard stillCurrent(), connectionEpoch == epoch, !phase.isSignedIn else { return }
        apply(.signInCancelled)
    }

    /// App-level deep-link entry. `ASWebAuthenticationSession` normally invokes
    /// the completion handler directly; this path exists for a callback that
    /// arrives through the app URL handler. A callback for an unrelated link or
    /// a replaced activation is ignored.
    func receiveCallback(_ url: URL) async {
        guard Self.isCloudCallback(url) else { return }
        guard stillCurrent() else { return }
        guard phase == .authorizing else { return }
        guard let activeCallbackState,
              Self.callbackState(url) == activeCallbackState
        else { return }
        // The URL-handler path takes ownership of this attempt. Retire the
        // system session so its later completion cannot cancel or fail the
        // now-signed-in account.
        isAuthenticationActive = false
        authenticator.cancel()
        apply(.authSheetDismissed)
        await complete(callbackURL: url, epoch: connectionEpoch)
    }

    private func authenticationDidFinish(
        callbackURL: URL?,
        error: Error?,
        epoch: UInt64
    ) async {
        guard isAuthenticationActive,
              stillCurrent(),
              connectionEpoch == epoch,
              phase == .authorizing
        else { return }
        isAuthenticationActive = false
        apply(.authSheetDismissed)
        if let callbackURL,
           Self.callbackState(callbackURL) != activeCallbackState {
            await service.cloudAuthCancel()
            guard stillCurrent(), connectionEpoch == epoch else { return }
            apply(.signInFailed(.security))
            return
        }
        if let error {
            await service.cloudAuthCancel()
            guard stillCurrent(), connectionEpoch == epoch else { return }
            if cloudAuthenticationWasCancelled(error) {
                apply(.signInCancelled)
            } else {
                apply(.signInFailed(.unavailable))
            }
            return
        }
        guard let callbackURL, Self.isCloudCallback(callbackURL) else {
            await service.cloudAuthCancel()
            guard stillCurrent(), connectionEpoch == epoch else { return }
            apply(.signInFailed(.security))
            return
        }
        await complete(callbackURL: callbackURL, epoch: epoch)
    }

    private func complete(callbackURL: URL, epoch: UInt64) async {
        guard stillCurrent(),
              connectionEpoch == epoch,
              phase == .authorizing,
              let activeCallbackState,
              Self.callbackState(callbackURL) == activeCallbackState
        else { return }
        apply(.completionStarted)
        do {
            let account = try await service.cloudAuthComplete(callbackURL: callbackURL)
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  phase == .completing
            else { return }
            apply(.completed(account))
            await loadDirectory(allowAutoRoute: true)
        } catch {
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  phase == .completing
            else { return }
            apply(.completionFailed(Self.code(for: error)))
        }
    }

    // MARK: - Sign-out

    /// Marks the locally retained account signed out after a scoped app-session
    /// revocation. Core already owns the pending remote sign-out record, so this
    /// only clears presentation; it never issues a second revocation.
    func markSignedOutLocally(pending: Bool) {
        resetSessionTransientState(cancelAuth: true, advanceEpoch: true)
        apply(.signedOutLocally(pending: pending))
    }

    /// Local sign-out. `logoutPending` records that Cloud could not confirm the
    /// remote revocation; Core retries it on the next account request.
    func signOut() async {
        guard case .signedIn = phase, !isSigningOut else { return }
        isSigningOut = true
        signOutErrorCode = nil
        defer { isSigningOut = false }
        activeCallbackState = nil
        beginConnectionEpoch()
        let epoch = connectionEpoch
        autoOpenedHostId = nil
        do {
            let complete = try await service.cloudSignOut()
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  case .signedIn = phase
            else { return }
            resetSessionTransientState()
            apply(.signedOut(pending: !complete))
            onSignedOut?()
        } catch {
            guard stillCurrent(),
                  connectionEpoch == epoch,
                  case .signedIn = phase
            else { return }
            let code = Self.code(for: error)
            if Self.isAuthorizationFailure(code) {
                endAuthorizedSession()
            } else {
                autoConnectingHostName = nil
                signOutErrorCode = code
                apply(.errorRaised(code))
            }
        }
    }

    // MARK: - Helpers

    static let callbackScheme = "whalerein"

    static func isCloudCallback(_ url: URL) -> Bool {
        url.scheme?.lowercased() == callbackScheme
            && url.host?.lowercased() == "auth"
            && url.path == "/callback"
    }

    static func code(for error: Error) -> AppErrorCode {
        (error as? SessionServiceError)?.code ?? .internalError
    }

    static func isAuthorizationFailure(_ code: AppErrorCode) -> Bool {
        // Only session loss ends the signed-in Cloud state. A pairing
        // authorization expiry (`.authorizationExpired`) is a connect/pairing
        // failure: Core keeps the account signed in and the user can request a
        // fresh pairing.
        code == .security || code == .revoked
    }

    private static func callbackState(_ url: URL) -> String? {
        URLComponents(url: url, resolvingAgainstBaseURL: false)?
            .queryItems?
            .first(where: { $0.name == "state" })?
            .value
    }

    /// Single reset boundary for all session-scoped transient UI/presentation
    /// state so sign-out, revocation, and local identity reset cannot drift or
    /// leave stale flags behind.
    private func resetSessionTransientState(
        cancelAuth: Bool = false,
        advanceEpoch: Bool = false
    ) {
        if cancelAuth {
            isAuthenticationActive = false
            authenticator.cancel()
        }
        signOutErrorCode = nil
        isSigningOut = false
        autoOpenedHostId = nil
        hasAttemptedAutoRoute = false
        autoConnectingHostName = nil
        activeCallbackState = nil
        resetDeviceManagementState()
        if advanceEpoch {
            beginConnectionEpoch()
        }
    }

    func endAuthorizedSession() {
        guard case .signedIn = phase else { return }
        resetSessionTransientState()
        apply(.sessionRevoked)
        onSignedOut?()
    }
}
