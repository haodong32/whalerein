// Pairing presentation state machine. Invitation validation happens locally
// first so errors are localized without touching the service; the service owns
// the confirmed fingerprint and the asynchronous decision.

import Foundation
import Observation
import WhaleReinMobile

@MainActor
@Observable
final class PairingModel {
    /// Kept as the model's public phase name for existing views and tests.
    typealias Phase = PairingPhase

    var invitationText: String = ""
    private(set) var state = PairingState()

    var phase: Phase { state.phase }
    var isBusy: Bool { state.isBusy }
    var parseError: InvitationParseError? { state.parseError }
    var errorKey: L10nKey? {
        if let parseError = state.parseError {
            return L10nKey.invitationErrorKey(for: parseError)
        }
        if let code = state.errorCode, case .failed = state.phase {
            return L10nKey.errorKey(for: code)
        }
        return nil
    }
    /// Transient invitation hint: a deep link queued while another pairing step
    /// is in flight, or an empty clipboard paste. The next input or submit
    /// attempt clears it so it never shadows a later validation or pairing error.
    var queuedLinkKey: L10nKey? {
        switch state.hint {
        case .linkQueued: .pairingLinkQueued
        case .pastedNothing: .invitationPastedNothing
        case nil: nil
        }
    }

    private func apply(_ event: PairingEvent) {
        state = PairingReduce.reduce(state, event)
    }

    private let bridge: AppStateBridge?
    var onPaired: ((String) -> Void)?
    /// Reports terminal access failures from asynchronous pairing outcomes,
    /// which Core does not see as a dispatch error.
    var onAccessLoss: ((AppErrorCode) -> Void)?
    private var lastSubmittedInvitation: String?
    private var pendingURL: URL?
    private var attemptGeneration: UInt64 = 0
    #if DEBUG
    var pairOverride: ((String) async throws -> PairingPrompt)?
    var decideOverride: ((Bool, String?) async throws -> Void)?
    #endif

    init(bridge: AppStateBridge?, onPaired: ((String) -> Void)? = nil) {
        self.bridge = bridge
        self.onPaired = onPaired
    }

    var prompt: PairingPrompt? {
        switch phase {
        case .awaitingConfirmation(let prompt), .confirming(let prompt):
            return prompt
        default:
            return nil
        }
    }

    var canResume: Bool {
        if case .failed = phase { return lastSubmittedInvitation != nil }
        return false
    }

    /// A link that arrived while another pairing step was running. It remains
    /// queued until it is drained or the attempt is reset.
    var hasQueuedLink: Bool { pendingURL != nil }

    func updateInvitation(_ text: String) {
        invitationText = text
        apply(.inputChanged)
    }

    func paste(_ text: String) {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            apply(.pastedNothing)
            return
        }
        updateInvitation(text)
    }

    func handleOpenURL(_ url: URL) async {
        // A link that arrives while a validation, confirmation or decision is
        // in flight is queued with visible feedback. It is processed after the
        // current step finishes instead of being dropped.
        if isBusy || prompt != nil {
            pendingURL = url
            apply(.linkQueued)
            return
        }
        updateInvitation(url.absoluteString)
        await submit()
    }

    func submit() async {
        guard !isBusy else { return }
        let raw = invitationText.trimmingCharacters(in: .whitespacesAndNewlines)
        switch InvitationParser.parse(raw) {
        case .failure(let error):
            apply(.parseFailed(error))
            return
        case .success:
            break
        }

        attemptGeneration &+= 1
        let generation = attemptGeneration
        apply(.submitStarted)
        lastSubmittedInvitation = raw
        do {
            let prompt = try await performPair(invitation: raw)
            guard generation == attemptGeneration else { return }
            apply(.submitSucceeded(prompt))
        } catch {
            guard generation == attemptGeneration else { return }
            fail(error)
        }
        guard generation == attemptGeneration else { return }
        await drainPendingLinkIfPossible()
    }

    func resume() async {
        guard lastSubmittedInvitation != nil else { return }
        await submit()
    }

    func confirm() async {
        guard case .awaitingConfirmation(let prompt) = phase, !isBusy else { return }
        attemptGeneration &+= 1
        let generation = attemptGeneration
        apply(.confirmStarted)
        do {
            try await performDecide(
                approved: true,
                expectedFingerprint: prompt.fingerprint
            )
            guard generation == attemptGeneration else { return }
            apply(.approved(hostId: prompt.hostId))
            // The success callback may still need to report a queued link that
            // is about to be dropped; clear it after the callback returns.
            onPaired?(prompt.hostId)
            pendingURL = nil
        } catch {
            guard generation == attemptGeneration else { return }
            fail(error)
        }
        guard generation == attemptGeneration else { return }
        if case .failed = phase {
            await drainPendingLinkIfPossible()
        }
    }

    func decline() async {
        guard prompt != nil, !isBusy else { return }
        attemptGeneration &+= 1
        let generation = attemptGeneration
        do {
            try await performDecide(approved: false, expectedFingerprint: nil)
            guard generation == attemptGeneration else { return }
            apply(.declined)
        } catch {
            guard generation == attemptGeneration else { return }
            fail(error)
        }
        guard generation == attemptGeneration else { return }
        await drainPendingLinkIfPossible()
    }

    func cancel() async {
        attemptGeneration &+= 1
        let generation = attemptGeneration
        await performCancel()
        guard generation == attemptGeneration else { return }
        apply(.cancelled)
        await drainPendingLinkIfPossible()
    }

    func reset() {
        attemptGeneration &+= 1
        apply(.reset)
        invitationText = ""
        lastSubmittedInvitation = nil
        pendingURL = nil
    }

    private func drainPendingLinkIfPossible() async {
        guard let url = pendingURL, !isBusy, prompt == nil else { return }
        pendingURL = nil
        apply(.linkDrained)
        updateInvitation(url.absoluteString)
        await submit()
    }

    private func fail(_ error: Error) {
        let code: AppErrorCode
        if let serviceError = error as? SessionServiceError {
            code = serviceError.code
        } else if let ffiError = error as? FfiError {
            code = AppStateBridge.appErrorCode(ffiError.code)
        } else {
            code = .internalError
        }
        apply(.failed(code))
        onAccessLoss?(code)
    }

    private func performPair(invitation: String) async throws -> PairingPrompt {
        #if DEBUG
        if let pairOverride {
            return try await pairOverride(invitation)
        }
        #endif
        guard let bridge else { throw SessionServiceError(.integrationUnavailable) }
        return try await bridge.pair(invitation: invitation)
    }

    private func performDecide(
        approved: Bool,
        expectedFingerprint: String?
    ) async throws {
        #if DEBUG
        if let decideOverride {
            try await decideOverride(approved, expectedFingerprint)
            return
        }
        #endif
        guard let bridge else { throw SessionServiceError(.integrationUnavailable) }
        try await bridge.decidePairing(
            approved: approved,
            expectedFingerprint: expectedFingerprint
        )
    }

    private func performCancel() async {
        await bridge?.cancelPairing()
    }
}

// MARK: - Screen state (platform UI flow)

struct PairingState: Equatable, Sendable {
    var phase: PairingPhase = .editing
    var errorCode: AppErrorCode?
    var parseError: InvitationParseError?
    var busy = false
    var hint: PairingHint?

    var prompt: PairingPrompt? {
        switch phase {
        case .awaitingConfirmation(let prompt), .confirming(let prompt): prompt
        default: nil
        }
    }

    var isBusy: Bool { busy }
}

enum PairingPhase: Equatable, Sendable {
    case editing
    case validating
    case awaitingConfirmation(PairingPrompt)
    case confirming(PairingPrompt)
    case paired(hostId: String)
    case declined
    case failed(AppErrorCode)
}

enum PairingHint: Equatable, Sendable {
    case pastedNothing
    case linkQueued
}

enum PairingEvent: Equatable, Sendable {
    case inputChanged
    case pastedNothing
    case parseFailed(InvitationParseError)
    case linkQueued
    case linkDrained
    case submitStarted
    case submitSucceeded(PairingPrompt)
    case submitFailed(AppErrorCode)
    case confirmStarted
    case approved(hostId: String)
    case declined
    case cancelled
    case failed(AppErrorCode)
    case reset
}

enum PairingReduce {
    static func reduce(_ state: PairingState, _ event: PairingEvent) -> PairingState {
        var state = state
        switch event {
        case .inputChanged:
            state.errorCode = nil
            state.parseError = nil
            state.hint = nil
            if case .failed = state.phase {
                state.phase = .editing
            }

        case .pastedNothing:
            state.hint = .pastedNothing

        case .parseFailed(let error):
            state.parseError = error
            state.phase = .editing
            state.hint = nil

        case .linkQueued:
            state.hint = .linkQueued

        case .linkDrained:
            state.hint = nil

        case .submitStarted:
            guard !state.busy else { break }
            state.busy = true
            state.errorCode = nil
            state.parseError = nil
            state.hint = nil
            state.phase = .validating

        case .submitSucceeded(let prompt):
            state.busy = false
            state.phase = .awaitingConfirmation(prompt)

        case .submitFailed(let code):
            state.busy = false
            state.errorCode = code
            state.hint = nil
            state.phase = .failed(code)

        case .confirmStarted:
            guard case .awaitingConfirmation(let prompt) = state.phase, !state.busy else { break }
            state.busy = true
            state.phase = .confirming(prompt)

        case .approved(let hostId):
            state.busy = false
            state.phase = .paired(hostId: hostId)
            state.hint = nil

        case .declined:
            state.busy = false
            state.phase = .declined
            state.errorCode = nil

        case .cancelled:
            state.busy = false
            state.phase = .editing
            state.errorCode = nil

        case .failed(let code):
            state.busy = false
            state.errorCode = code
            state.hint = nil
            state.phase = .failed(code)

        case .reset:
            state = PairingState()
        }
        return state
    }
}
