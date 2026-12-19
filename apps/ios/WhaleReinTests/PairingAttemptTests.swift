// Pairing presentation regressions for late async results after a reset.

import Foundation
import Testing
@testable import WhaleRein

@MainActor
private final class PairingAttemptGate {
    private var pairContinuation: CheckedContinuation<PairingPrompt, Error>?
    private var decideContinuation: CheckedContinuation<Void, Error>?

    var waitingForPair: Bool { pairContinuation != nil }
    var waitingForDecide: Bool { decideContinuation != nil }

    func pair(_ invitation: String) async throws -> PairingPrompt {
        try await withCheckedThrowingContinuation { continuation in
            pairContinuation = continuation
        }
    }

    func decide(_ approved: Bool, _ fingerprint: String?) async throws {
        try await withCheckedThrowingContinuation { continuation in
            decideContinuation = continuation
        }
    }

    func releasePair(_ prompt: PairingPrompt) {
        pairContinuation?.resume(returning: prompt)
        pairContinuation = nil
    }

    func releaseDecide() {
        decideContinuation?.resume(returning: ())
        decideContinuation = nil
    }
}

@Suite("Pairing attempt fences")
@MainActor
struct PairingAttemptTests {
    private let invitation =
        "whalerein://pair?access=https%3A%2F%2Fstudio-mac.access.whalerein.test&token=fixturetoken1234&host=studio-mac"
    private let secondInvitation =
        "whalerein://pair?access=https%3A%2F%2Fstudio-other.access.whalerein.test&token=fixturetoken5678&host=studio-other"

    private var prompt: PairingPrompt {
        PairingPrompt(
            hostId: "studio-mac",
            accessURL: URL(string: "https://studio-mac.access.whalerein.test")!,
            fingerprint: "fingerprint",
            fingerprintDisplay: "Fingerprint",
            displayName: "Studio Mac",
            osFamily: "macOS",
            expiresAt: Date(timeIntervalSince1970: 2_000)
        )
    }

    private func waitUntil(
        _ condition: @MainActor () -> Bool,
        timeout: Duration = .seconds(2)
    ) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    @Test("reset during pair prevents a late prompt from reappearing")
    func resetDuringPairDropsLatePrompt() async throws {
        let gate = PairingAttemptGate()
        let model = PairingModel(bridge: nil)
        model.pairOverride = { invitation in
            try await gate.pair(invitation)
        }
        model.updateInvitation(invitation)

        let task = Task { await model.submit() }
        #expect(await waitUntil { gate.waitingForPair && model.phase == .validating })
        model.reset()
        gate.releasePair(prompt)
        await task.value

        #expect(model.phase == .editing)
    }

    @Test("reset during confirmation prevents a late approval from pairing")
    func resetDuringConfirmationDropsLateApproval() async throws {
        let gate = PairingAttemptGate()
        let model = PairingModel(bridge: nil)
        model.pairOverride = { _ in prompt }
        model.decideOverride = { approved, fingerprint in
            try await gate.decide(approved, fingerprint)
        }
        var pairedHosts: [String] = []
        model.onPaired = { pairedHosts.append($0) }
        model.updateInvitation(invitation)

        await model.submit()
        #expect(model.phase == .awaitingConfirmation(prompt))

        let task = Task { await model.confirm() }
        #expect(await waitUntil { gate.waitingForDecide && model.phase == .confirming(prompt) })
        model.reset()
        gate.releaseDecide()
        await task.value

        #expect(model.phase == .editing)
        #expect(pairedHosts.isEmpty)
    }

    @Test("a queued link stays visible until it is drained, cancelled or the model resets")
    func queuedLinkFlagTracksPendingState() async throws {
        let model = PairingModel(bridge: nil)
        let prompt = self.prompt
        model.pairOverride = { _ in prompt }
        model.decideOverride = { _, _ in }
        model.updateInvitation(invitation)
        await model.submit()
        #expect(model.phase == .awaitingConfirmation(prompt))

        await model.handleOpenURL(URL(string: secondInvitation)!)
        #expect(model.hasQueuedLink)

        await model.decline()
        #expect(!model.hasQueuedLink)
        #expect(model.phase == .awaitingConfirmation(prompt))

        await model.handleOpenURL(URL(string: secondInvitation)!)
        #expect(model.hasQueuedLink)
        await model.cancel()
        #expect(!model.hasQueuedLink)
        #expect(model.phase == .awaitingConfirmation(prompt))

        await model.handleOpenURL(URL(string: secondInvitation)!)
        #expect(model.hasQueuedLink)
        model.reset()
        #expect(!model.hasQueuedLink)

        model.updateInvitation(invitation)
        await model.submit()
        await model.handleOpenURL(URL(string: secondInvitation)!)
        #expect(model.hasQueuedLink)
        await model.confirm()
        #expect(!model.hasQueuedLink)
    }
}
