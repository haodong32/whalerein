import XCTest
@testable import WhaleRein
import WhaleReinMobile

@MainActor
final class AppStateBridgeTests: XCTestCase {
    func testScenarioProjectsConversationAndModelStores() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let conversation = try XCTUnwrap(bridge.conversation)
        XCTAssertEqual(conversation.timeline.count, 2)
        XCTAssertEqual(conversation.approvals.count, 1)
        XCTAssertEqual(conversation.questions.batches.count, 1)
        XCTAssertEqual(conversation.delivery.selected, .queue)
        XCTAssertTrue(conversation.composer.canSend)

        let management = try XCTUnwrap(bridge.sessionManagement)
        XCTAssertEqual(management.catalogStatus, .ready)
        XCTAssertEqual(management.picker?.choices.count, 3)
        XCTAssertEqual(management.picker?.effective?.effortName, "High")
        XCTAssertEqual(bridge.scenarioId, "conversation.idle-ready")
    }

    func testDispatchSendReconcilesTheOptimisticMessage() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        try await bridge.dispatch(.sendMessage(text: "hello", delivery: .queue))
        let conversation = try XCTUnwrap(bridge.conversation)
        XCTAssertEqual(conversation.timeline.count, 3)
        XCTAssertEqual(conversation.command.status, .settled)
        XCTAssertEqual(conversation.timeline.last?.role, .user)
        XCTAssertEqual(conversation.timeline.last?.state, .committed)
    }

    func testLivePreviewDeltaAssemblesStreamingText() throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        bridge.apply(
            .textDelta(
                session: SessionRef(hostId: "host-local", sessionId: "session-running"),
                attemptId: "attempt-1",
                blockId: "block-1",
                chunk: "Hel",
                replace: false,
                incomplete: false
            )
        )
        bridge.apply(
            .textDelta(
                session: SessionRef(hostId: "host-local", sessionId: "session-running"),
                attemptId: "attempt-1",
                blockId: "block-1",
                chunk: "lo",
                replace: false,
                incomplete: false
            )
        )
        XCTAssertEqual(bridge.live.text, "Hello")
        XCTAssertEqual(bridge.live.attemptId, "attempt-1")
    }

    func testUnknownScenarioReportsATypedCode() {
        XCTAssertThrowsError(try AppStateBridge.scenario("missing")) { error in
            XCTAssertEqual((error as? FfiError)?.code, .unknownScenario)
            XCTAssertEqual(error.appErrorCode, .invalidInput)
        }
    }

    private func settledPairing(_ bridge: AppStateBridge) async -> PairingSnapshot? {
        for _ in 0..<400 {
            bridge.refresh(.shell)
            if let pairing = bridge.shell?.pairing, pairing.outcome != nil {
                return pairing
            }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return bridge.shell?.pairing
    }

    func testPairingPromptAndApprovalCrossTheShellProjection() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let prompt = try await bridge.pair(
            invitation: "whalerein://pair?v=1&host=host-local&token=t"
        )
        XCTAssertEqual(prompt.hostId, "host-local")
        XCTAssertEqual(prompt.fingerprint, String(repeating: "ab", count: 32))
        XCTAssertFalse(prompt.fingerprintDisplay.isEmpty)
        XCTAssertEqual(
            prompt.expiresAt.timeIntervalSince1970,
            1_700_000_620,
            accuracy: 0.001
        )
        XCTAssertNotNil(bridge.shell?.pairing.prompt)

        try await bridge.decidePairing(
            approved: true,
            expectedFingerprint: prompt.fingerprint
        )
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.hostId, "host-local")
        XCTAssertNil(pairing.outcome?.code)
    }

    func testPairingDeclineReportsCancelled() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        _ = try await bridge.pair(
            invitation: "whalerein://pair?v=1&host=host-local&token=t"
        )
        try await bridge.decidePairing(approved: false, expectedFingerprint: nil)
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.code, "cancelled")
        XCTAssertNil(pairing.outcome?.hostId)
    }

    func testPairingCancelClearsThePendingPrompt() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        _ = try await bridge.pair(
            invitation: "whalerein://pair?v=1&host=host-local&token=t"
        )
        await bridge.cancelPairing()
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.code, "cancelled")
    }

    func testPairingInputErrorsAreTyped() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        do {
            _ = try await bridge.pair(invitation: "")
            XCTFail("empty invitation must fail")
        } catch let error as SessionServiceError {
            XCTAssertEqual(error.code, .invalidInput)
        }
    }
}
