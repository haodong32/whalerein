// Standalone pairing flow state (scan -> preflight -> fingerprint -> pair).
//
// The flow owns one `PairingModel` over a bridge supplied by the runtime. When
// the app is on Cloud that bridge is a temporary in-memory Standalone bridge and
// nothing is persisted until Core reports a completed pairing; when the app is
// already on Standalone it is the active bridge and no second controller opens.
// Every user-visible transition happens here so the view stays a renderer.

import Foundation
import Observation
import WhaleReinMobile

enum StandalonePairingOutcome: Equatable, Sendable {
    case pending
    case completed(hostId: String)
    case failed(AppErrorCode)
}

enum StandalonePairingDrawer: String, Equatable, Sendable, CaseIterable, Identifiable {
    case link
    case ca

    var id: String { rawValue }
}

/// Intents the flow needs from the shell. The runtime owns the temporary bridge,
/// the configuration document and the activation switch; the model never touches
/// a service directly.
struct StandalonePairingFlowActions {
    var importCA: (String) async -> AppErrorCode?
    var removeCA: () async -> AppErrorCode?
    var onCompleted: (String) -> Void
    var onAccessLoss: (AppErrorCode) -> Void
}

@MainActor
@Observable
final class StandalonePairingFlowModel {
    private(set) var pairing: PairingModel
    private(set) var preflight: InvitationPreflight?
    private(set) var outcome: StandalonePairingOutcome = .pending
    /// Terminal pairing failure that keeps the scanner surface (so CA import and
    /// retry stay reachable) instead of replacing the whole flow.
    private(set) var failureCode: AppErrorCode?
    /// Flow-level validation feedback (parse error, server mismatch, clipboard).
    private(set) var flowErrorKey: L10nKey?
    private(set) var serverMismatchOrigin: String?
    private(set) var hasCA: Bool
    private(set) var isCAWorking = false
    private(set) var isClipboardPillVisible = false
    var drawer: StandalonePairingDrawer?
    private(set) var lastInvitation: String?

    private var bridge: AppStateBridge
    private let actions: StandalonePairingFlowActions
    /// The link that arrived while another pairing step (preflight, pairing start
    /// or the fingerprint decision) was in flight. Core rejects a second
    /// `PairingStart` while an attempt is open, so submitting it immediately would
    /// replace the fingerprint page with a conflict failure and strand the live
    /// attempt; it is drained once the current step settles.
    private var pendingLink: String?
    /// One user intent at a time for the whole preflight+pairing sequence. The
    /// preflight is a Core round trip, so without this a double tap on Continue
    /// or a camera link could start a second submission.
    private var isSubmitting = false
    #if DEBUG
    /// Deterministic preflight seam for previews and golden snapshots; the
    /// production path always asks Core.
    var preflightOverride: ((String) async throws -> InvitationPreflight)?
    #endif

    init(
        bridge: AppStateBridge,
        hasCA: Bool,
        actions: StandalonePairingFlowActions
    ) {
        self.bridge = bridge
        self.hasCA = hasCA
        self.actions = actions
        self.pairing = PairingModel(bridge: bridge)
        self.pairing.onAccessLoss = actions.onAccessLoss
        self.pairing.onPaired = completionHandler()
    }

    var isBusy: Bool { isSubmitting || pairing.isBusy || isCAWorking }
    var isCompleted: Bool {
        if case .completed = outcome { return true }
        return false
    }
    var prompt: PairingPrompt? { pairing.prompt }
    var invitationText: String { pairing.invitationText }
    /// Visible feedback that a link is waiting for the current step to settle.
    var queuedLinkKey: L10nKey? { pendingLink == nil ? nil : .pairingLinkQueued }
    /// Whether a link is still queued when the flow completes; the runtime
    /// reports it as discarded instead of dropping it silently.
    var hasQueuedLink: Bool { pendingLink != nil }

    var errorKey: L10nKey? {
        if let flowErrorKey { return flowErrorKey }
        if let failureCode { return L10nKey.errorKey(for: failureCode) }
        return nil
    }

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
        isClipboardPillVisible = hasClipboardStrings && outcome == .pending && !isBusy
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
        pairing.updateInvitation(text)
        flowErrorKey = nil
        serverMismatchOrigin = nil
    }

    // MARK: - Intents

    func submit() async {
        guard outcome == .pending, !isBusy else { return }
        let raw = pairing.invitationText.trimmingCharacters(in: .whitespacesAndNewlines)
        await submit(raw: raw)
    }

    /// Any link source (clipboard pill, deep link, camera payload) funnels here.
    func submitLink(_ raw: String) async {
        guard outcome == .pending else { return }
        isClipboardPillVisible = false
        guard !isBusy, prompt == nil else {
            // The current step owns the flow; keep the newest link for later
            // instead of restarting the attempt under the user.
            pendingLink = raw
            flowErrorKey = nil
            return
        }
        pairing.updateInvitation(raw)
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
        guard outcome == .pending else { return }
        isClipboardPillVisible = false
        await submitLink(url.absoluteString)
    }

    func confirm() async {
        guard prompt != nil, outcome == .pending, !isBusy else { return }
        flowErrorKey = nil
        await pairing.confirm()
        settleAfterPairingCall()
        await drainPendingLink()
    }

    func decline() async {
        guard prompt != nil, !isBusy else { return }
        await pairing.decline()
        preflight = nil
        drawer = nil
        pairing.reset()
        // Declining returns to the scanner, so a link that arrived behind the
        // prompt is the user's newest intent and is still usable.
        await drainPendingLink()
    }

    /// Leaving the fingerprint page cancels the in-flight attempt and returns to
    /// the scanner. It never changes the active instance.
    func cancelConfirmation() async {
        await pairing.cancel()
        preflight = nil
        drawer = nil
        flowErrorKey = nil
        // The whole container is being torn down by an explicit user cancel; the
        // queue goes away with it.
        pendingLink = nil
    }

    func retry() async {
        guard let lastInvitation, !isBusy, prompt == nil else { return }
        flowErrorKey = nil
        pairing.updateInvitation(lastInvitation)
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
            flowErrorKey = L10nKey.errorKey(for: code)
            return
        }
        hasCA = true
        if failureCode == .tlsUntrusted {
            failureCode = nil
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
            flowErrorKey = L10nKey.errorKey(for: code)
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

    // MARK: - Runtime bridge reload

    /// A CA import/removal rewrites the instance config, and Core reads trust at
    /// open time, so the runtime rebuilds the bridge and hands it back here.
    func replaceBridge(_ bridge: AppStateBridge, hasCA: Bool) {
        let preservedLink = lastInvitation ?? pairing.invitationText
        self.bridge = bridge
        self.hasCA = hasCA
        preflight = nil
        failureCode = nil
        // Keep a queued link across the reload: the runtime hands the new bridge
        // back while the CA change is still in flight, and the caller drains the
        // queue once the change succeeds.
        let pairing = PairingModel(bridge: bridge)
        if !preservedLink.isEmpty {
            pairing.updateInvitation(preservedLink)
        }
        pairing.onAccessLoss = actions.onAccessLoss
        pairing.onPaired = completionHandler()
        self.pairing = pairing
    }

    // MARK: - Private

    /// One submission at a time across parse, preflight and the Core pairing
    /// start, then drain the newest link that arrived while it was in flight.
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
        switch InvitationParser.parse(raw) {
        case .failure(let error):
            flowErrorKey = L10nKey.invitationErrorKey(for: error)
            return
        case .success:
            break
        }
        // Core preflight is side-effect free: it canonicalizes the origin and
        // reports a server conflict before any pairing traffic starts.
        do {
            let preflight = try await performPreflight(raw)
            if let bound = preflight.conflictsWithBoundOrigin, !bound.isEmpty {
                serverMismatchOrigin = bound
                flowErrorKey = .standalonePairingServerMismatchTitle
                return
            }
            self.preflight = preflight
        } catch {
            flowErrorKey = L10nKey.errorKey(for: Self.map(error))
            return
        }
        lastInvitation = raw
        pairing.updateInvitation(raw)
        await pairing.submit()
        settleAfterPairingCall()
    }

    /// Process the link that arrived while another step owned the flow. A link
    /// that arrived during the fingerprint prompt stays queued until that prompt
    /// is resolved (confirm, cancel or failure) so the page is never replaced
    /// under the user.
    private func drainPendingLink() async {
        guard outcome == .pending, !isBusy, prompt == nil, let next = pendingLink else { return }
        pendingLink = nil
        await submitLink(next)
    }

    private func performPreflight(_ raw: String) async throws -> InvitationPreflight {
        #if DEBUG
        if let preflightOverride {
            return try await preflightOverride(raw)
        }
        #endif
        return try await bridge.pairingPreflight(uri: raw)
    }

    private func settleAfterPairingCall() {
        switch pairing.phase {
        case .failed(let code):
            applyFailure(code)
        default:
            break
        }
    }

    private func applyFailure(_ code: AppErrorCode) {
        failureCode = code
        // A certificate-trust failure is actionable: open the CA drawer so the
        // user can import the self-signed root and retry.
        if code == .tlsUntrusted {
            drawer = .ca
        }
        if code == .serverMismatch, serverMismatchOrigin == nil {
            serverMismatchOrigin = preflight?.accessOrigin
        }
    }

    private func completionHandler() -> (String) -> Void {
        { [weak self] hostId in
            guard let self, self.outcome == .pending else { return }
            self.outcome = .completed(hostId: hostId)
            self.actions.onCompleted(hostId)
        }
    }

    private static func map(_ error: Error) -> AppErrorCode {
        if let service = error as? SessionServiceError { return service.code }
        if let ffi = error as? FfiError { return AppStateBridge.appErrorCode(ffi.code) }
        return .internalError
    }
}
