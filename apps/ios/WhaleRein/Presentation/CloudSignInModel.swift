// Cloud sign-in and directory presentation.
//
// Core owns the whole Cloud domain: the native attempt, the verified account,
// the directory landing rule, directory freshness, the quota-retry sequence and
// the authorization-failure account reset. This model owns only the
// `ASWebAuthenticationSession` glue, sheet/dismissal state, localized error
// mapping and one-shot user intents. It reads Core's generated `CloudSnapshot`
// directly; no Swift Cloud mirror type sits in between.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class CloudSignInModel {
    let fence: CloudSignInFence
    let bridge: AppStateBridge
    private let authenticator: any CloudWebAuthenticator
    /// AppRuntime supplies the live activation check. Tests can flip it to model
    /// a switch that happened while the system sheet was open.
    private let fenceIsCurrent: @MainActor () -> Bool

    /// Called only after Core confirmed the computer grant (or for an already
    /// authorized computer). It must never run for an eligible row alone.
    var onOpenHost: ((String) -> Void)?
    /// Called after Core ended the signed-in account (local sign-out, confirmed
    /// revocation or an authorization failure Core resolved).
    var onSignedOut: (() -> Void)?

    /// Core's projected Cloud state, updated through `syncProjection()` /
    /// `reconcileAccountReset()` so fenced or revoked background pushes cannot
    /// overwrite the active presentation underneath a flow.
    private(set) var projection: CloudSnapshot

    /// Localized presentation of the last dispatch failure. Core's own scoped
    /// error stays in the projection for diagnostics.
    var errorCode: ErrorCode?
    /// The system authentication sheet is on screen.
    var authPresented = false
    /// The last attempt ended because the user cancelled the sheet.
    private(set) var wasCancelled = false

    var isSigningOut = false
    /// The failure Core recorded for one Cloud surface, if any.
    ///
    /// Core projects every Cloud failure together with the scope that produced
    /// it (`directory`, `devices`, `connect`, …), and that record survives a
    /// push that lands after the dispatch returned. Reading it here keeps the
    /// failure in one place instead of one shell field per screen.
    func coreFailure(for scope: CloudErrorScope) -> ErrorCode? {
        guard projection.errorScope == scope else { return nil }
        return projection.error?.code
    }

    /// Failure to render on the directory surface: an explicit dispatch error
    /// (such as connect or retained-rows refresh), else Core's directory-scoped
    /// record for a failed empty-directory read.
    var directoryFailureCode: ErrorCode? {
        errorCode ?? coreFailure(for: .directory)
    }

    /// Last sign-out failure. Kept separate from `errorCode` so a directory or
    /// connect error is not presented as a sign-out error.
    var signOutErrorCode: ErrorCode?
    var signOutErrorKey: L10nKey? {
        signOutErrorCode.map { $0.errorKey(surface: .cloudService) }
    }

    /// Host auto-opened or auto-connected by the latest landing decision.
    /// Cold-start restore prefers this over stale shell last-session/default
    /// fallbacks. The runtime reads it to route the launched Host, so it stays
    /// on the parent even though `CloudDirectoryModel` performs the landing.
    var autoOpenedHostId: String?
    /// Auto-connect (or device-removal retry) progress label.
    var autoConnectingHostName: String?

    /// Directory, landing and device-sheet presentation. The signed-in screens
    /// read this child model; the parent composes it and keeps the sign-in
    /// state machine and the session routing flags.
    let directory: CloudDirectoryModel

    /// Transient OAuth phase owned by the system-sheet glue. When nil the phase
    /// comes straight from Core's projection.
    var transientPhase: CloudSignInPhase?
    /// True while the system sheet owns the attempt. A completion that races a
    /// local cancellation is ignored instead of completing the old attempt.
    private var isAuthenticationActive = false
    /// Identity of the system-sheet attempt a completion may settle. A
    /// cancelled session reports its completion asynchronously and can arrive
    /// after a newer attempt has opened the sheet; the older token keeps it
    /// from cancelling or completing the new attempt.
    private var authenticationAttempt: UInt64 = 0
    /// OAuth `state` carried by the authorization URL the live system sheet is
    /// completing. An app-level callback delivered for a different attempt must
    /// not cancel the live sheet or consume the pending attempt.
    private var attemptAuthorizationState: String?

    init(
        bridge: AppStateBridge,
        fence: CloudSignInFence,
        authenticator: (any CloudWebAuthenticator)? = nil,
        fenceIsCurrent: @escaping @MainActor () -> Bool = { true }
    ) {
        self.bridge = bridge
        self.fence = fence
        self.authenticator = authenticator ?? WebAuthenticationSessionRunner()
        self.fenceIsCurrent = fenceIsCurrent
        self.projection = bridge.cloudProjection
        self.directory = CloudDirectoryModel()
        self.directory.attach(owner: self)
    }

    // MARK: - Projection
    var phase: CloudSignInPhase {
        if let transientPhase { return transientPhase }
        guard projection.phase == .signedIn, let account = projection.account else {
            return .signedOut
        }
        return .signedIn(account)
    }

    var account: CloudAccountProfile? { projection.account }
    var isSignedIn: Bool { phase.isSignedIn }
    var isBusy: Bool {
        switch phase {
        case .starting, .authorizing, .completing, .restoring:
            return true
        case .signedOut, .signedIn:
            return false
        }
    }
    /// Core could not confirm the remote sign-out; it retries on the next call.
    var logoutPending: Bool { projection.logoutPending }
    /// Cloud environment Core resolved from the opened instance.
    var environment: String { projection.environment }
    var isAuthPresented: Bool { authPresented }
    /// Cancelling is meaningful only while the provider sheet is being prepared
    /// or shown; once the exchange is handed to Core it is not cancellable.
    var canCancelSignIn: Bool { phase.isCancellable }

    func stillCurrent() -> Bool {
        fenceIsCurrent()
    }

    /// Reconcile Core's projection. Returns true when Core ended the
    /// signed-in account, clearing local presentation and firing `onSignedOut`
    /// exactly once.
    @discardableResult
    func reconcileAccountReset(dismissDevicesSheet: Bool = false) -> Bool {
        guard syncProjection() else { return false }
        if dismissDevicesSheet {
            directory.isPresentingDevicesSheet = false
        }
        onSignedOut?()
        return true
    }

    /// Re-read Core's projection without firing `onSignedOut` (used when the
    /// caller itself handles the sign-out transition).
    @discardableResult
    func syncProjection() -> Bool {
        let hadAccount = projection.account != nil
        projection = bridge.cloudProjection
        guard hadAccount, projection.account == nil else { return false }
        clearSessionPresentation()
        return true
    }

    /// Reset every session-scoped presentation flag. Core owns the session and
    /// the device retry; this only clears the UI.
    func clearSessionPresentation() {
        if isAuthenticationActive {
            // An authorization sheet must not outlive the session it belongs to.
            authenticator.cancel()
        }
        transientPhase = nil
        isAuthenticationActive = false
        authPresented = false
        attemptAuthorizationState = nil
        signOutErrorCode = nil
        isSigningOut = false
        autoOpenedHostId = nil
        autoConnectingHostName = nil
        directory.clearSessionPresentation()
    }

    // MARK: - Restore

    /// Restores the locally retained session and verifies it against Cloud.
    ///
    /// `allowAutoRoute` gates the landing decision after the directory loads.
    /// Launch/sign-in restores act on Core's landing rule; recovery after a
    /// local identity reset passes `false` so the user picks the computer to
    /// connect again instead of retrying the connect that just hit the
    /// revocation.
    func restore(allowAutoRoute: Bool = true) async {
        // Idempotent: a model seeded from an already signed-in projection still
        // verifies the retained session and refreshes the directory.
        guard transientPhase == nil else { return }
        errorCode = nil
        autoOpenedHostId = nil
        transientPhase = .restoring
        do {
            try await bridge.cloudStatus()
            guard stillCurrent() else { return }
            transientPhase = nil
            if reconcileAccountReset() { return }
            guard projection.phase == .signedIn else { return }
            // Verify the retained session before resolving the directory, so a
            // revoked session can never auto-open or auto-connect a computer.
            await verifySession()
            guard stillCurrent(), projection.phase == .signedIn else { return }
            await directory.loadDirectory(allowAutoRoute: allowAutoRoute)
        } catch {
            guard stillCurrent() else { return }
            transientPhase = nil
            if reconcileAccountReset() { return }
            // A retained signed-in account survives a transient status-read
            // failure; surface the typed error on the directory surface so an
            // empty directory cannot sit on an endless spinner with no request
            // in flight. A manual refresh (or the next verified restore)
            // clears it.
            errorCode = Self.code(for: error)
        }
    }

    /// Recovery after a local identity reset on a Cloud installation.
    ///
    /// Core's `ForgetLocalDevice` clears pairing and the revoked block while
    /// keeping the Cloud account signed in. The model drops stale presentation
    /// and restores the retained account from Core. The directory loads without
    /// auto-routing (see `restore(allowAutoRoute:)`).
    func resumeAfterDeviceReset() async {
        clearSessionPresentation()
        await restore(allowAutoRoute: false)
    }

    /// Reset the transient state a shell-seeded cold-start restore owns.
    ///
    /// Returns false when the model already owns a phase (an explicit sign-in,
    /// restore or signed-in session); the shell projection must never overwrite
    /// it.
    func prepareForShellRestore() -> Bool {
        guard transientPhase == nil, !isSigningOut else { return false }
        errorCode = nil
        autoOpenedHostId = nil
        isAuthenticationActive = false
        authPresented = false
        attemptAuthorizationState = nil
        return true
    }

    /// Seed the presentation from Core's pushed projection.
    ///
    /// The cache-first Bootstrap publish already carries the retained account,
    /// so this performs no network read. `allowAutoRoute` lets a caller that has
    /// verified the session act on Core's landing rule.
    func applyShellRestore(allowAutoRoute: Bool = false) async {
        guard prepareForShellRestore() else { return }
        if reconcileAccountReset() { return }
        guard projection.phase == .signedIn, allowAutoRoute else { return }
        await directory.land()
    }

    /// Apply a newer pushed Cloud projection without reading the network.
    func applyShellDirectory() {
        guard !isSigningOut else { return }
        _ = reconcileAccountReset()
    }

    /// Verifies the retained session against Cloud. An offline failure keeps the
    /// local session (Core keeps the account); a session loss surfaces as a
    /// signed-out projection and Core owns the reset.
    func verifySession() async {
        guard projection.phase == .signedIn else { return }
        do {
            try await bridge.cloudRefreshStatus()
            guard stillCurrent() else { return }
            _ = reconcileAccountReset()
        } catch {
            guard stillCurrent() else { return }
            // A verification failure that Core answers with a signed-out
            // projection is a real session end; any other failure keeps the
            // retained session and is repaired by the next directory read.
            _ = reconcileAccountReset()
        }
    }

    // MARK: - Sign-in

    /// Every sign-in starts from a clean system sheet, one button, no account reuse.
    func signIn() async {
        guard !isBusy, projection.phase != .signedIn else { return }
        errorCode = nil
        wasCancelled = false
        authPresented = false
        autoOpenedHostId = nil
        transientPhase = .starting
        do {
            // Core decides whether a pending attempt can be recovered or a
            // fresh authorization attempt is required. A nil attempt means Core
            // already recovered the signed-in session.
            guard let attempt = try await bridge.cloudAuthStart() else {
                guard stillCurrent(), transientPhase == .starting else { return }
                transientPhase = nil
                if reconcileAccountReset() { return }
                if projection.phase == .signedIn {
                    await directory.loadDirectory(allowAutoRoute: true)
                }
                return
            }
            guard stillCurrent(), transientPhase == .starting else {
                await bridge.cloudAuthCancel()
                return
            }
            guard let url = URL(string: attempt.url) else {
                await bridge.cloudAuthCancel()
                transientPhase = nil
                errorCode = .unavailable
                return
            }
            transientPhase = .authorizing
            authPresented = true
            isAuthenticationActive = true
            authenticationAttempt &+= 1
            let attemptToken = authenticationAttempt
            attemptAuthorizationState = CloudAuthCallbackState.formValue(named: "state", in: url)
            authenticator.authenticate(
                url: url,
                callbackURLScheme: CloudSignInModel.callbackScheme,
                ephemeral: true
            ) { [weak self] callbackURL, error in
                Task { @MainActor [weak self] in
                    await self?.authenticationDidFinish(
                        attemptToken: attemptToken,
                        callbackURL: callbackURL,
                        error: error
                    )
                }
            }
        } catch {
            guard stillCurrent(), transientPhase == .starting else { return }
            transientPhase = nil
            if reconcileAccountReset() { return }
            errorCode = Self.code(for: error)
        }
    }

    /// Cancels an in-flight system sheet and the Core attempt.
    func cancelSignIn() async {
        guard canCancelSignIn, projection.phase != .signedIn else { return }
        isAuthenticationActive = false
        authPresented = false
        attemptAuthorizationState = nil
        authenticator.cancel()
        transientPhase = nil
        wasCancelled = true
        await bridge.cloudAuthCancel()
        guard stillCurrent() else { return }
        _ = syncProjection()
    }

    /// App-level deep-link entry. `ASWebAuthenticationSession` normally invokes
    /// the completion handler directly; this path exists for a callback that
    /// arrives through the app URL handler while the attempt is authorizing.
    ///
    /// Only a callback naming the live attempt's OAuth `state` is forwarded;
    /// a stale or foreign callback must not cancel the sheet the user is
    /// completing. Core still owns the exchange-time state validation.
    func receiveCallback(_ url: URL) async {
        guard Self.isCloudCallback(url) else { return }
        guard stillCurrent(), transientPhase == .authorizing else { return }
        guard CloudAuthCallbackState.matches(url, expectedState: attemptAuthorizationState) else {
            // A stale or foreign callback names a different OAuth state. Core
            // would reject it, but forwarding it would cancel the live sheet and
            // consume the callback for the attempt the user is actually
            // completing; leave the live attempt untouched.
            return
        }
        isAuthenticationActive = false
        authenticator.cancel()
        authPresented = false
        await complete(callbackURL: url)
    }

    private func authenticationDidFinish(
        attemptToken: UInt64,
        callbackURL: URL?,
        error: Error?
    ) async {
        guard attemptToken == authenticationAttempt,
              isAuthenticationActive,
              stillCurrent(),
              transientPhase == .authorizing
        else { return }
        isAuthenticationActive = false
        authPresented = false
        attemptAuthorizationState = nil
        if let error {
            await bridge.cloudAuthCancel()
            guard stillCurrent() else { return }
            transientPhase = nil
            if cloudAuthenticationWasCancelled(error) {
                wasCancelled = true
            } else {
                errorCode = .unavailable
            }
            return
        }
        guard let callbackURL, Self.isCloudCallback(callbackURL) else {
            await bridge.cloudAuthCancel()
            guard stillCurrent() else { return }
            transientPhase = nil
            errorCode = .unauthorized
            return
        }
        await complete(callbackURL: callbackURL)
    }

    private func complete(callbackURL: URL) async {
        guard stillCurrent(), transientPhase == .authorizing else { return }
        attemptAuthorizationState = nil
        transientPhase = .completing
        do {
            // Core owns lost-exchange recovery when the exchange outcome is
            // uncertain and retains the pending attempt if recovery also fails.
            try await bridge.cloudAuthComplete(callbackURL: callbackURL)
            await finishCompletedSignIn()
        } catch {
            guard stillCurrent(), transientPhase == .completing else { return }
            transientPhase = nil
            if reconcileAccountReset() { return }
            guard projection.phase != .signedIn else { return }
            errorCode = Self.code(for: error)
        }
    }

    /// Apply the projection after Core completed or recovered the exchange.
    private func finishCompletedSignIn() async {
        guard stillCurrent(), transientPhase == .completing else { return }
        transientPhase = nil
        if reconcileAccountReset() { return }
        guard projection.phase == .signedIn else { return }
        await directory.loadDirectory(allowAutoRoute: true)
    }

    // MARK: - Sign-out

    /// Follow Core's authoritative signed-out projection from the runtime's
    /// auth-change hook. Core already reset the account; `pending` is only kept
    /// for the call site because `logoutPending` is projected.
    func markSignedOutLocally(pending _: Bool) {
        isAuthenticationActive = false
        authenticator.cancel()
        clearSessionPresentation()
        _ = syncProjection()
    }

    /// Local sign-out. `logoutPending` records that Cloud could not confirm the
    /// remote revocation; Core retries it on the next account request.
    func signOut() async {
        guard projection.phase == .signedIn, !isSigningOut else { return }
        isSigningOut = true
        signOutErrorCode = nil
        defer { isSigningOut = false }
        autoOpenedHostId = nil
        autoConnectingHostName = nil
        do {
            try await bridge.cloudSignOut()
            guard stillCurrent() else { return }
            let ended = syncProjection()
            guard ended || projection.phase != .signedIn else { return }
            onSignedOut?()
        } catch {
            guard stillCurrent() else { return }
            if reconcileAccountReset() { return }
            guard projection.phase == .signedIn else { return }
            // Core kept the account: the remote sign-out failed transiently.
            signOutErrorCode = Self.code(for: error)
        }
    }

    // MARK: - Helpers

    static let callbackScheme = "whalerein"

    static func isCloudCallback(_ url: URL) -> Bool {
        url.scheme?.lowercased() == callbackScheme
            && url.host?.lowercased() == "auth"
            && url.path == "/callback"
    }

    static func code(for error: Error) -> ErrorCode {
        error.coreErrorCode
    }
}
