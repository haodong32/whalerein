// Cloud sign-in and directory presentation.
//
// Core owns the whole Cloud domain: the native attempt, the verified account,
// the directory landing rule, directory freshness, the quota-retry sequence and
// the authorization-failure account reset. This model owns only the
// `ASWebAuthenticationSession` glue, sheet/dismissal state, localized error
// mapping and one-shot user intents. No fence here re-derives a Cloud business
// decision; the remaining fences order presentation callbacks.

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
    /// Called after Core ended the signed-in account (local sign-out, confirmed
    /// revocation or an authorization failure Core resolved).
    var onSignedOut: (() -> Void)?

    /// Core's projected Cloud state, re-read after every dispatch and every
    /// pushed shell snapshot.
    private(set) var projection: CloudCoreProjection

    /// Localized presentation of the last dispatch failure. Core's own scoped
    /// error stays in the projection for diagnostics.
    var errorCode: AppErrorCode?
    /// The system authentication sheet is on screen.
    private(set) var authPresented = false
    /// The last attempt ended because the user cancelled the sheet.
    private(set) var wasCancelled = false

    private(set) var isSigningOut = false
    /// Last sign-out failure. Kept separate from `errorCode` so a directory or
    /// connect error is not presented as a sign-out error.
    private(set) var signOutErrorCode: AppErrorCode?
    var signOutErrorKey: L10nKey? {
        signOutErrorCode.map { L10nKey.errorKey(for: $0, surface: .cloudService) }
    }

    /// Host auto-opened or auto-connected by the latest landing decision.
    /// Cold-start restore prefers this over stale shell last-session/default
    /// fallbacks.
    var autoOpenedHostId: String?
    /// Auto-connect (or device-removal retry) progress label.
    var autoConnectingHostName: String?

    /// Presentation-only spinner for a directory dispatch. Core owns the read
    /// and the freshness; the controller publishes its completion in one
    /// transition, so this never gates a decision.
    var isRefreshingDirectory = false
    /// A directory read failed while no rows were retained. The unavailable
    /// surface renders this code; the banner stays reserved for a failed
    /// refresh that kept rows, matching the previous single-message surface.
    var directoryReadErrorCode: AppErrorCode?
    /// Presentation-only connect marker: Core publishes the connect result in
    /// one transition, so the row progress is local UI.
    var connectingHostId: String?

    // MARK: Device-management sheet presentation
    //
    // Which sheet is open, which row is busy and the last scoped error are UI.
    // The device list, the quota and the retry sequence are Core's.

    var isLoadingDevices = false
    var revokingDeviceId: String?
    var devicesErrorCode: AppErrorCode?
    var devicesErrorKey: L10nKey? {
        devicesErrorCode.map { L10nKey.errorKey(for: $0, surface: .cloudService) }
    }
    var isPresentingDevicesSheet = false
    var removingHostId: String?

    /// Transient OAuth phase owned by the system-sheet glue. When nil the phase
    /// comes straight from Core's projection.
    private var transientPhase: CloudSignInPhase?
    /// True while the system sheet owns the attempt. A completion that races a
    /// local cancellation is ignored instead of completing the old attempt.
    private var isAuthenticationActive = false
    /// Presentation-only fence for the auto-route callback: opening another
    /// computer or asking for the full picker invalidates a completion that is
    /// still in flight. Core keeps owning the connect itself.
    var autoRouteFence: UInt64 = 0
    /// Presentation-only fence for device-list reads: a slower pre-revoke list
    /// must not replace the post-revoke one.
    var devicesFence: UInt64 = 0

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
        self.projection = service.cloudProjection
    }

    // MARK: - Projection

    var phase: CloudSignInPhase {
        if let transientPhase { return transientPhase }
        guard projection.phase == .signedIn, let account = projection.account else {
            return .signedOut
        }
        return .signedIn(account)
    }

    var account: CloudAccount? { projection.account }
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

    /// Directory rows and load state. Core projects the rows and the freshness;
    /// the presentation only decides which surface to render.
    var directory: CloudDirectoryState {
        guard projection.phase == .signedIn else { return .idle }
        if !projection.directory.isEmpty { return .loaded(projection.directory) }
        if isRefreshingDirectory { return .loading }
        if let directoryReadErrorCode { return .unavailable(directoryReadErrorCode) }
        if let errorCode { return .unavailable(errorCode) }
        return projection.directoryFresh ? .empty : .loading
    }
    var directoryErrorKey: L10nKey? {
        errorCode.map { L10nKey.errorKey(for: $0) }
    }
    /// Core decides whether the visible rows may be acted on.
    var isDirectoryFresh: Bool { projection.directoryFresh }
    var isConnectingHostId: String? {
        connectingHostId ?? projection.connectingHostId
    }
    /// Computer whose device-quota connect Core will retry after a removal.
    var removalRetryHostId: String? { projection.removalRetry?.hostId }

    var devices: [CloudClientDevice] { projection.devices }
    var deviceLimit: UInt32 { projection.deviceLimit }
    var activeDeviceCount: UInt32 { projection.activeDeviceCount }
    var activeDevices: [CloudClientDevice] { devices.filter(\.isActive) }

    /// What the signed-in device sheet renders for the current read state.
    /// A failed read with no rows is `unavailable`, never `empty`, so an
    /// offline or failing directory does not masquerade as an empty workspace.
    var devicesPresentation: CloudDevicesPresentation {
        if !activeDevices.isEmpty { return .list }
        if let devicesErrorCode { return .unavailable(devicesErrorCode) }
        return isLoadingDevices ? .loading : .empty
    }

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
        projection = service.cloudProjection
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
        connectingHostId = nil
        isPresentingDevicesSheet = false
        revokingDeviceId = nil
        removingHostId = nil
        isLoadingDevices = false
        devicesErrorCode = nil
        directoryReadErrorCode = nil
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
            _ = try await service.cloudStatus()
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
            await loadDirectory(allowAutoRoute: allowAutoRoute)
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
        await land()
    }

    /// Apply a newer pushed Cloud projection without reading the network.
    func applyShellDirectory() {
        guard !isSigningOut else { return }
        if syncProjection() {
            onSignedOut?()
        }
    }

    /// Explicit refresh of the directory. Never changes the signed-in account.
    func refreshDirectory() async {
        await loadDirectory()
    }

    /// Verifies the retained session against Cloud. An offline failure keeps the
    /// local session (Core keeps the account); a session loss surfaces as a
    /// signed-out projection and Core owns the reset.
    func verifySession() async {
        guard projection.phase == .signedIn else { return }
        do {
            _ = try await service.cloudRefreshStatus()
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

    /// Every sign-in starts from a clean system sheet. There is one signed-out
    /// state, one button, and no silent reuse of the provider's previous
    /// account.
    func signIn() async {
        guard !isBusy, projection.phase != .signedIn else { return }
        errorCode = nil
        wasCancelled = false
        authPresented = false
        autoOpenedHostId = nil
        transientPhase = .starting
        do {
            let attempt = try await service.cloudAuthStart()
            guard stillCurrent(), transientPhase == .starting else {
                await service.cloudAuthCancel()
                return
            }
            transientPhase = .authorizing
            authPresented = true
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
        await service.cloudAuthCancel()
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
            await service.cloudAuthCancel()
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
            await service.cloudAuthCancel()
            guard stillCurrent() else { return }
            transientPhase = nil
            errorCode = .security
            return
        }
        await complete(callbackURL: callbackURL)
    }

    private func complete(callbackURL: URL) async {
        guard stillCurrent(), transientPhase == .authorizing else { return }
        transientPhase = .completing
        do {
            _ = try await service.cloudAuthComplete(callbackURL: callbackURL)
            guard stillCurrent(), transientPhase == .completing else { return }
            transientPhase = nil
            if syncProjection() {
                onSignedOut?()
                return
            }
            guard projection.phase == .signedIn else { return }
            await loadDirectory(allowAutoRoute: true)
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
            _ = try await service.cloudSignOut()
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

    static func code(for error: Error) -> AppErrorCode {
        (error as? SessionServiceError)?.code ?? .internalError
    }
}

#if DEBUG
extension CloudSignInModel {
    /// Snapshot-fixture seam: stage a deterministic presentation state without
    /// an OAuth sheet or a Core dispatch.
    ///
    /// Debug builds only. The release surface keeps every presentation flag
    /// private, so a production caller can only reach these states through
    /// `signIn`/`signOut`/the pushed Core projection.
    func testStagePresentation(
        phase: CloudSignInPhase? = nil,
        errorCode: AppErrorCode? = nil,
        directoryError: AppErrorCode? = nil,
        authPresented: Bool = false,
        isSigningOut: Bool = false,
        signOutErrorCode: AppErrorCode? = nil
    ) {
        transientPhase = phase
        self.errorCode = errorCode
        directoryReadErrorCode = directoryError
        self.authPresented = authPresented
        self.isSigningOut = isSigningOut
        self.signOutErrorCode = signOutErrorCode
    }
}
#endif
