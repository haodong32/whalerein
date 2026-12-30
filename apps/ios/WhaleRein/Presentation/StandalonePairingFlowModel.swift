// Standalone pairing flow shell state (scan -> preflight -> fingerprint -> pair).
//
// Core owns the pairing attempt: the confirmed prompt, the loading flag and the
// typed terminal outcome all arrive on `ShellSnapshot.pairing`. This model keeps
// only the shell duties — the temporary Cloud bridge lifecycle handoff, the CA
// drawer, the scanner session and the local link queue — and forwards the three
// pairing intents. It never parses an invitation or reduces pairing phases.
//
// When the app is on Cloud the bridge is a temporary in-memory Standalone bridge
// and nothing is persisted until Core reports a completed pairing; when the app
// is already on Standalone it is the active bridge and no second controller
// opens.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class StandalonePairingFlowModel {
    private(set) var preflight: InvitationPreflight?
    /// Terminal operational failure that keeps the scanner surface (so CA import
    /// and retry stay reachable) instead of replacing the whole flow.
    private(set) var failureCode: ErrorCode?
    /// Typed-failure copy the shared error-code map cannot express.
    private(set) var failureKey: L10nKey?
    /// Inline validation feedback (invitation grammar, server mismatch, clipboard).
    private(set) var flowErrorKey: L10nKey?
    private(set) var serverMismatchOrigin: String?
    private(set) var hasCA: Bool
    private(set) var isCAWorking = false
    private(set) var isClipboardPillVisible = false
    var drawer: StandalonePairingDrawer?
    private(set) var lastInvitation: String?
    /// Text in the manual-link drawer. Purely local input state.
    private(set) var invitationText: String = ""

    private var bridge: AppStateBridge?
    private let actions: StandalonePairingFlowActions
    /// The link that arrived while another pairing step (preflight, pairing start
    /// or the fingerprint decision) was in flight. Core rejects a second
    /// `PairingSubmit` while an attempt is open, so it is drained once the
    /// current step settles instead of replacing the fingerprint page.
    private var pendingLink: String?
    /// One user intent at a time for the whole preflight+pairing sequence.
    private var isSubmitting = false
    /// A `PairingSubmit` was dispatched and Core has not published a prompt or a
    /// terminal outcome for it yet.
    private var attemptStarted = false
    /// An approval was sent; the terminal outcome has not arrived yet. Core
    /// commits the pairing after the decision, so this window can be long.
    private var isAwaitingDecisionResult = false
    /// Confirmed Host reported by the projection. Set once; the runtime tears the
    /// container down.
    private var completedHostId: String?
    #if DEBUG
    /// Deterministic preflight seam for previews and golden snapshots; the
    /// production path always asks Core.
    var preflightOverride: ((String) async throws -> InvitationPreflight)?
    /// Test seam: the bridge this flow currently drives (it changes after a CA
    /// reload). Production code always uses the private stored bridge.
    var bridgeForTesting: AppStateBridge? { bridge }
    #endif

    init(
        bridge: AppStateBridge,
        hasCA: Bool,
        actions: StandalonePairingFlowActions
    ) {
        self.bridge = bridge
        self.hasCA = hasCA
        self.actions = actions
    }

    // MARK: - Core projection

    /// Confirmed Host prompt rendered from the Core projection.
    var prompt: PairingPrompt? {
        guard let prompt = bridge?.shell?.pairing.prompt,
              let accessURL = URL(string: prompt.accessUrl) else { return nil }
        return PairingPrompt(
            hostId: prompt.hostId,
            accessURL: accessURL,
            fingerprint: prompt.fingerprint,
            fingerprintDisplay: prompt.fingerprintDisplay,
            displayName: prompt.displayName,
            osFamily: prompt.osFamily,
            expiresAt: Date(timeIntervalSince1970: Double(prompt.expiresAtUnixMs) / 1000)
        )
    }

    /// Core confirmed a Host; the runtime is committing the activation.
    var isCompleted: Bool { completedHostId != nil }

    /// The shell owns one user intent at a time: preflight, submit, or the
    /// post-decision commit window.
    var isBusy: Bool {
        if isSubmitting || isCAWorking || isAwaitingDecisionResult { return true }
        if attemptStarted, prompt == nil, bridge?.shell?.pairing.outcome == nil {
            return true
        }
        return false
    }

    /// The approval is in flight and the Host is committing. Drives the
    /// confirmation page's spinner and disabled buttons.
    var isConfirming: Bool { isAwaitingDecisionResult }

    /// Visible feedback that a link is waiting for the current step to settle.
    var queuedLinkKey: L10nKey? { pendingLink == nil ? nil : .pairingLinkQueued }
    /// Whether a link is still queued when the flow completes; the runtime
    /// reports it as discarded instead of dropping it silently.
    var hasQueuedLink: Bool { pendingLink != nil }

    var errorKey: L10nKey? { flowErrorKey ?? failureKey ?? failureCode?.errorKey }

    /// A timeout or denied local-network permission on a private address is the
    /// actionable local-network case; public servers keep the generic timeout.
    var showsLocalNetworkHint: Bool {
        guard let preflight, preflight.isLocalNetwork else { return false }
        return failureCode == .timeout || failureCode == .localNetworkDenied
    }

    var caStatusKey: L10nKey {
        hasCA ? .standalonePairingCAConfigured : .standalonePairingCANotConfigured
    }

    // MARK: - View lifecycle

    func viewAppeared(hasClipboardStrings: Bool) {
        isClipboardPillVisible = hasClipboardStrings && !isCompleted && !isBusy
    }

    func toggleDrawer(_ next: StandalonePairingDrawer) {
        drawer = drawer == next ? nil : next
    }

    func showDrawer(_ next: StandalonePairingDrawer) {
        drawer = next
    }

    func hideDrawer() {
        drawer = nil
    }

    func updateInvitation(_ text: String) {
        invitationText = text
        flowErrorKey = nil
        serverMismatchOrigin = nil
    }

    /// The manual-link continue action needs a non-blank invitation and no
    /// in-flight step. The scanner fallback and the drawer share this rule, so
    /// it lives here instead of being derived in the view.
    var canSubmitInvitation: Bool {
        !isBusy && !invitationText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    // MARK: - Intents

    func submit() async {
        guard !isCompleted, !isBusy, prompt == nil else { return }
        let raw = invitationText.trimmingCharacters(in: .whitespacesAndNewlines)
        await submit(raw: raw)
    }

    /// Any link source (clipboard pill, deep link, camera payload) funnels here.
    func submitLink(_ raw: String) async {
        guard !isCompleted else { return }
        isClipboardPillVisible = false
        guard !isBusy, prompt == nil else {
            // The current step owns the flow; keep the newest link for later
            // instead of restarting the attempt under the user.
            pendingLink = raw
            flowErrorKey = nil
            return
        }
        invitationText = raw
        await submit(raw: raw)
    }

    func useClipboard(_ text: String?) async {
        let raw = (text ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty,
              let url = URL(string: raw),
              InvitationParser.isPairingRoute(url)
        else {
            flowErrorKey = .standalonePairingClipboardInvalid
            return
        }
        await submitLink(raw)
    }

    func handleOpenURL(_ url: URL) async {
        guard !isCompleted else { return }
        isClipboardPillVisible = false
        await submitLink(url.absoluteString)
    }

    func confirm() async {
        guard let prompt, !isCompleted, !isBusy else { return }
        flowErrorKey = nil
        failureCode = nil
        failureKey = nil
        isAwaitingDecisionResult = true
        await bridge?.decidePairing(
            approved: true,
            expectedFingerprint: prompt.fingerprint
        )
        // The terminal outcome arrives through the projection; a refused decision
        // means the projection already superseded this prompt.
    }

    func decline() async {
        guard prompt != nil, !isBusy else { return }
        // Rejecting is a local decision: the terminal `cancelled` outcome must
        // not surface as a failure after the container returns to the scanner.
        attemptStarted = false
        await bridge?.decidePairing(approved: false, expectedFingerprint: nil)
        preflight = nil
        drawer = nil
        flowErrorKey = nil
        failureCode = nil
        failureKey = nil
        await drainPendingLink()
    }

    /// Leaving the fingerprint page cancels the in-flight attempt and returns to
    /// the scanner. It never changes the active instance.
    func cancelConfirmation() async {
        attemptStarted = false
        isAwaitingDecisionResult = false
        await bridge?.cancelPairing()
        preflight = nil
        drawer = nil
        flowErrorKey = nil
        failureCode = nil
        failureKey = nil
        // The whole container is being torn down by an explicit user cancel; the
        // queue goes away with it.
        pendingLink = nil
    }

    func retry() async {
        guard let lastInvitation, !isBusy, prompt == nil, !isCompleted else { return }
        flowErrorKey = nil
        failureCode = nil
        failureKey = nil
        serverMismatchOrigin = nil
        invitationText = lastInvitation
        await submit(raw: lastInvitation)
    }

    func importCA(pem: String) async {
        let trimmed = pem.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isCAWorking else { return }
        let shouldAutoRetry = failureCode == .tlsUntrusted && lastInvitation != nil
        isCAWorking = true
        flowErrorKey = nil
        let code = await actions.importCA(trimmed)
        isCAWorking = false
        if let code {
            flowErrorKey = code.errorKey
            return
        }
        hasCA = true
        if failureCode == .tlsUntrusted {
            failureCode = nil
            failureKey = nil
        }
        drawer = nil
        if pendingLink != nil {
            // A link arrived while the CA change reloaded the bridge; it is the
            // user's newest intent and must be attempted, not dropped.
            await drainPendingLink()
        } else if shouldAutoRetry {
            await retry()
        }
    }

    func removeCA() async {
        guard !isCAWorking else { return }
        isCAWorking = true
        flowErrorKey = nil
        let code = await actions.removeCA()
        isCAWorking = false
        if let code {
            flowErrorKey = code.errorKey
            return
        }
        hasCA = false
        await drainPendingLink()
    }

    /// The file picker handed back something this device could not read or
    /// decode. Surface the existing configuration error copy instead of the
    /// silent no-op the importer used to be.
    func reportCAImportFailure() {
        flowErrorKey = .errorConfiguration
    }

    // MARK: - Projection reconciliation

    /// Reconcile the local presentation with Core's pairing projection.
    ///
    /// The runtime calls this on every projection change. The returned event is
    /// the only thing the runtime acts on: a confirmed Host to commit, or an
    /// access failure that changes the root lifecycle. Stale outcomes (one from
    /// an attempt this flow never started) are ignored.
    func applyPairingProjection() -> StandalonePairingProjectionEvent? {
        let pairing = bridge?.shell?.pairing
        guard let outcome = pairing?.outcome else { return nil }
        guard attemptStarted else { return nil }
        attemptStarted = false
        isAwaitingDecisionResult = false
        if let hostId = outcome.hostId, !hostId.isEmpty {
            completedHostId = hostId
            flowErrorKey = nil
            failureCode = nil
            failureKey = nil
            return .completed(hostId: hostId)
        }
        let code = Self.presentationCode(for: outcome)
        // A reject/cancel this flow initiated is not an error surface.
        guard code != .cancelled else { return nil }
        if Self.isInvitationValidationFailure(code) {
            if let failure = outcome.failure {
                flowErrorKey = L10nKey.pairingFailureKey(for: failure)
            } else {
                flowErrorKey = code.errorKey
            }
        } else {
            failureCode = code
            failureKey = outcome.failure.map(L10nKey.pairingFailureKey(for:))
            applyFailurePresentation(code)
            schedulePendingLinkDrain()
        }
        return .failed(code)
    }

    // MARK: - Runtime bridge reload

    /// A CA import/removal rewrites the instance config, and Core reads trust at
    /// open time, so the runtime rebuilds the bridge and hands it back here.
    func replaceBridge(_ bridge: AppStateBridge, hasCA: Bool) {
        let preservedLink = lastInvitation ?? invitationText
        self.bridge = bridge
        self.hasCA = hasCA
        preflight = nil
        failureCode = nil
        failureKey = nil
        attemptStarted = false
        isAwaitingDecisionResult = false
        // Keep a queued link across the reload: the runtime hands the new bridge
        // back while the CA change is still in flight, and the caller drains the
        // queue once the change succeeds.
        if !preservedLink.isEmpty {
            invitationText = preservedLink
        }
    }

    /// Drop the controller reference during temporary-session teardown so the
    /// Core bridge and its file handles are released before activation opens the
    /// same Standalone instance directory again. Active-standalone flows never
    /// call this; their runtime continues to own the bridge.
    func releaseBridge() {
        bridge = nil
    }

    // MARK: - Private

    /// One submission at a time across preflight and the Core pairing submit,
    /// then drain the newest link that arrived while it was in flight.
    private func submit(raw: String) async {
        isSubmitting = true
        await performSubmit(raw: raw)
        isSubmitting = false
        await drainPendingLink()
    }

    private func performSubmit(raw: String) async {
        flowErrorKey = nil
        serverMismatchOrigin = nil
        failureCode = nil
        failureKey = nil
        // Core preflight is side-effect free: it canonicalizes the origin and
        // reports a server conflict before any pairing traffic starts. A grammar
        // failure is left to `PairingSubmit` so the typed parse result reaches
        // the shell as one projection instead of Swift-side validation.
        do {
            let preflight = try await performPreflight(raw)
            if let bound = preflight.conflictsWithBoundOrigin, !bound.isEmpty {
                serverMismatchOrigin = bound
                flowErrorKey = .standalonePairingServerMismatchTitle
                return
            }
            self.preflight = preflight
        } catch {
            let code = Self.map(error)
            guard Self.shouldSubmitDespitePreflightFailure(code) else {
                flowErrorKey = L10nKey.errorKey(for: code)
                return
            }
        }
        lastInvitation = raw
        attemptStarted = true
        do {
            guard let bridge else {
                attemptStarted = false
                return
            }
            try await bridge.submitPairing(uri: raw)
        } catch {
            attemptStarted = false
            flowErrorKey = L10nKey.errorKey(for: Self.map(error))
        }
    }

    /// Process the link that arrived while another step owned the flow.
    private func drainPendingLink() async {
        guard !isCompleted, !isBusy, prompt == nil, let next = pendingLink else { return }
        pendingLink = nil
        await submitLink(next)
    }

    /// A projection notification is synchronous; the drain it triggers is a user
    /// intent and runs as its own task.
    private func schedulePendingLinkDrain() {
        guard pendingLink != nil else { return }
        Task { @MainActor [weak self] in
            await self?.drainPendingLink()
        }
    }

    private func performPreflight(_ raw: String) async throws -> InvitationPreflight {
        #if DEBUG
        if let preflightOverride {
            return try await preflightOverride(raw)
        }
        #endif
        guard let bridge else { throw CancellationError() }
        return try await bridge.pairingPreflight(uri: raw)
    }

    private func applyFailurePresentation(_ code: ErrorCode) {
        // A certificate-trust failure is actionable: open the CA drawer so the
        // user can import the self-signed root and retry.
        if code == .tlsUntrusted {
            drawer = .ca
        }
        if code == .serverMismatch, serverMismatchOrigin == nil {
            serverMismatchOrigin = preflight?.accessOrigin
        }
    }

    /// Map the projection's typed failure to the presentation error code.
    ///
    /// Two actionable codes survive only in the retained legacy `code` because
    /// the typed enum folds both into `unavailable`: a TLS trust failure (offer
    /// the CA drawer) and a denied local-network path (offer the LAN hint).
    static func presentationCode(for outcome: AppPairingOutcome) -> ErrorCode {
        switch outcome.code {
        case "tls_untrusted": return .tlsUntrusted
        case "local_network_denied": return .localNetworkDenied
        default: break
        }
        guard let failure = outcome.failure else { return .internal }
        return failure.coreCode
    }

    /// Invitation-grammar failures are inline input feedback, not operational
    /// attempt failures that keep a retry card on the scanner.
    private static func isInvitationValidationFailure(_ code: ErrorCode) -> Bool {
        switch code {
        case .invalidInput, .invitationInvalid, .invitationExpired, .insecureDowngrade:
            return true
        default:
            return false
        }
    }

    /// A preflight failure that Core would report again as the attempt's typed
    /// outcome must not stop the submission: the grammar belongs to Core, and
    /// access failures (revoked, incompatible protocol, TLS trust) are only
    /// observable through the pairing projection the reconciliation translates.
    private static func shouldSubmitDespitePreflightFailure(_ code: ErrorCode) -> Bool {
        if isInvitationValidationFailure(code) { return true }
        switch code {
        case .revoked, .protocolIncompatible, .tlsUntrusted:
            return true
        default:
            return false
        }
    }

    private static func map(_ error: Error) -> ErrorCode {
        error.coreErrorCode
    }
}
