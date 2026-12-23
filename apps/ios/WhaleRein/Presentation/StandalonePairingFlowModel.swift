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

    var isBusy: Bool { pairing.isBusy || isCAWorking }
    var isCompleted: Bool {
        if case .completed = outcome { return true }
        return false
    }
    var prompt: PairingPrompt? { pairing.prompt }
    var invitationText: String { pairing.invitationText }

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
        isClipboardPillVisible = hasClipboardStrings && outcome == .pending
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
        guard outcome == .pending, !pairing.isBusy, !isCAWorking else { return }
        let raw = pairing.invitationText.trimmingCharacters(in: .whitespacesAndNewlines)
        await submit(raw: raw)
    }

    /// Any link source (clipboard pill, deep link, camera payload) funnels here.
    func submitLink(_ raw: String) async {
        guard outcome == .pending, !pairing.isBusy, !isCAWorking else { return }
        isClipboardPillVisible = false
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
        guard prompt != nil, outcome == .pending, !pairing.isBusy else { return }
        flowErrorKey = nil
        await pairing.confirm()
        settleAfterPairingCall()
    }

    func decline() async {
        guard prompt != nil, !pairing.isBusy else { return }
        await pairing.decline()
        preflight = nil
        drawer = nil
        pairing.reset()
    }

    /// Leaving the fingerprint page cancels the in-flight attempt and returns to
    /// the scanner. It never changes the active instance.
    func cancelConfirmation() async {
        await pairing.cancel()
        preflight = nil
        drawer = nil
        flowErrorKey = nil
    }

    func retry() async {
        guard let lastInvitation else { return }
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
        if shouldAutoRetry {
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
        let pairing = PairingModel(bridge: bridge)
        if !preservedLink.isEmpty {
            pairing.updateInvitation(preservedLink)
        }
        pairing.onAccessLoss = actions.onAccessLoss
        pairing.onPaired = completionHandler()
        self.pairing = pairing
    }

    // MARK: - Private

    private func submit(raw: String) async {
        flowErrorKey = nil
        serverMismatchOrigin = nil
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
