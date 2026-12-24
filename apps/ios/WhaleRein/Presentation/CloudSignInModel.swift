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

    /// Core's projected Cloud state, re-read after every dispatch and every
    /// pushed shell snapshot.
    private(set) var projection: CloudSnapshot

    /// Localized presentation of the last dispatch failure. Core's own scoped
    /// error stays in the projection for diagnostics.
    var errorCode: ErrorCode?
    /// The system authentication sheet is on screen.
    var authPresented = false
    /// The last attempt ended because the user cancelled the sheet.
    private(set) var wasCancelled = false

    var isSigningOut = false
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

    func stillCurrent() -> Bool {
        fenceIsCurrent()
    }

    /// Re-read Core's projection. Returns true when Core ended the signed-in
    /// account, so the caller can route exactly once.
    ///
    /// The account reset is Core's: a security failure, a revoked App session
    /// and an explicit sign-out all arrive as `account == nil` here instead of
    /// being classified by the shell.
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
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            // Verify the retained session before resolving the directory, so a
            // revoked session can never auto-open or auto-connect a computer.
            await verifySession()
            guard stillCurrent(), projection.phase == .signedIn else { return }
            await directory.loadDirectory(allowAutoRoute: allowAutoRoute)
        } catch {
            guard stillCurrent() else { return }
            transientPhase = nil
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase != .signedIn else { return }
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
        return true
    }

    /// Seed the presentation from Core's pushed projection.
    ///
    /// The cache-first Bootstrap publish already carries the retained account,
    /// so this performs no network read. `allowAutoRoute` lets a caller that has
    /// verified the session act on Core's landing rule.
    func applyShellRestore(allowAutoRoute: Bool = false) async {
        guard prepareForShellRestore() else { return }
        if syncProjection() {
            onSignedOut?()
            return
        }
        guard projection.phase == .signedIn, allowAutoRoute else { return }
        await directory.land()
    }

    /// Apply a newer pushed Cloud projection without reading the network.
    func applyShellDirectory() {
        guard !isSigningOut else { return }
        if syncProjection() {
            onSignedOut?()
        }
    }

    /// Explicit refresh of the directory. Never changes the signed-in account.
    ///
    /// The signed-in screens act on the composed `directory` child; this hook
    /// stays on the parent for the runtime's projection-driven refresh.
    func refreshDirectory() async {
        await directory.refreshDirectory()
    }

    /// Composition forwarder for the paired-root surfaces that hold the sign-in
    /// model rather than the directory child. Both intents are the directory
    /// model's; the signed-in screens act on the child directly.
    func connect(_ host: CloudDirectoryHostEntry) async {
        await directory.connect(host)
    }

    func openDevicesSheet() {
        directory.openDevicesSheet()
    }

    /// Verifies the retained session against Cloud. An offline failure keeps the
    /// local session (Core keeps the account); a session loss surfaces as a
    /// signed-out projection and Core owns the reset.
    func verifySession() async {
        guard projection.phase == .signedIn else { return }
        do {
            try await bridge.cloudRefreshStatus()
            guard stillCurrent() else { return }
            if syncProjection() { onSignedOut?() }
        } catch {
            guard stillCurrent() else { return }
            // A verification failure that Core answers with a signed-out
            // projection is a real session end; any other failure keeps the
            // retained session and is repaired by the next directory read.
            if syncProjection() { onSignedOut?() }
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
            let attempt = try await bridge.cloudAuthStart()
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
            authenticator.authenticate(
                url: url,
                callbackURLScheme: CloudSignInModel.callbackScheme,
                ephemeral: true
            ) { [weak self] callbackURL, error in
                Task { @MainActor [weak self] in
                    await self?.authenticationDidFinish(callbackURL: callbackURL, error: error)
                }
            }
        } catch {
            guard stillCurrent() else { return }
            transientPhase = nil
            errorCode = Self.code(for: error)
        }
    }

    /// Cancels an in-flight system sheet and the Core attempt.
    func cancelSignIn() async {
        guard projection.phase != .signedIn else { return }
        isAuthenticationActive = false
        authPresented = false
        authenticator.cancel()
        transientPhase = nil
        wasCancelled = true
        await bridge.cloudAuthCancel()
        guard stillCurrent() else { return }
        _ = syncProjection()
    }

    /// App-level deep-link entry. `ASWebAuthenticationSession` normally invokes
    /// the completion handler directly; this path exists for a callback that
    /// arrives through the app URL handler.
    ///
    /// Every Cloud callback is forwarded: Core owns the OAuth `state` check and
    /// rejects a callback that does not match the pending attempt.
    func receiveCallback(_ url: URL) async {
        guard Self.isCloudCallback(url) else { return }
        guard stillCurrent(), transientPhase == .authorizing else { return }
        isAuthenticationActive = false
        authenticator.cancel()
        authPresented = false
        await complete(callbackURL: url)
    }

    private func authenticationDidFinish(callbackURL: URL?, error: Error?) async {
        guard isAuthenticationActive,
              stillCurrent(),
              transientPhase == .authorizing
        else { return }
        isAuthenticationActive = false
        authPresented = false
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
        transientPhase = .completing
        do {
            try await bridge.cloudAuthComplete(callbackURL: callbackURL)
            guard stillCurrent(), transientPhase == .completing else { return }
            transientPhase = nil
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            await directory.loadDirectory(allowAutoRoute: true)
        } catch {
            guard stillCurrent(), transientPhase == .completing else { return }
            transientPhase = nil
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase != .signedIn else { return }
            errorCode = Self.code(for: error)
        }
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
            if syncProjection() {
                onSignedOut?()
                return
            }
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
