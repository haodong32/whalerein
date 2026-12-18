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
        let picker = try XCTUnwrap(management.picker)
        XCTAssertEqual(picker.groups.count, 1)
        XCTAssertEqual(picker.groups.first?.name, "OpenAI")
        XCTAssertEqual(picker.groups.first?.models.count, 2)
        XCTAssertEqual(picker.groups.first?.models.first?.providerName, "OpenAI")
        XCTAssertEqual(picker.groups.first?.models.first?.modelName, "GPT-5")
        XCTAssertEqual(picker.groups.first?.models.first?.isEffective, true)
        XCTAssertEqual(picker.groups.first?.models.first?.disambiguateProvider, false)
        XCTAssertEqual(picker.groups.first?.isEffective, true)
        XCTAssertFalse(picker.showGroups)
        XCTAssertTrue(picker.failures.isEmpty)
        XCTAssertEqual(picker.effective?.effortName, "High")
        XCTAssertEqual(picker.defaultNote, "GPT-5 · High")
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

    func testLiveDeltaIgnoresOtherSessionsAndResetsOnConversationSwitch() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        let active = SessionRef(hostId: "host-local", sessionId: "session-running")
        let foreign = SessionRef(hostId: "host-local", sessionId: "session-other")

        bridge.apply(
            .textDelta(
                session: active,
                attemptId: "attempt-1",
                blockId: "block-1",
                chunk: "Active",
                replace: false,
                incomplete: false
            )
        )
        // A delayed delta from another session must not leak into the open conversation.
        bridge.apply(
            .textDelta(
                session: foreign,
                attemptId: "attempt-foreign",
                blockId: "block-1",
                chunk: "Foreign",
                replace: false,
                incomplete: false
            )
        )
        XCTAssertEqual(bridge.live.text, "Active")
        XCTAssertEqual(bridge.live.attemptId, "attempt-1")

        // Opening another conversation must reset any streaming live reply state.
        await bridge.openConversation(hostId: "host-local", sessionId: "session-other", title: "Other")
        XCTAssertEqual(bridge.live.text, "")
        XCTAssertTrue(bridge.live.tools.isEmpty)
        XCTAssertNil(bridge.live.attemptId)
    }

    func testToolOnlyTurnClearsOnPreviewCleared() throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        let active = SessionRef(hostId: "host-local", sessionId: "session-running")

        bridge.apply(
            .toolDelta(
                session: active,
                attemptId: "attempt-tools-only",
                callId: "call-1",
                name: "shell",
                summary: "ls",
                state: .running,
                progress: nil,
                failureCode: nil
            )
        )
        XCTAssertEqual(bridge.live.tools.count, 1)
        XCTAssertEqual(bridge.live.attemptId, "attempt-tools-only")

        bridge.apply(.previewCleared(session: active))
        XCTAssertTrue(bridge.live.tools.isEmpty, "tool-only turn must clear on Core previewCleared")
    }

    func testMultiBlockLiveStreamingAndPreviewCleared() throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        let active = SessionRef(hostId: "host-local", sessionId: "session-running")

        bridge.apply(LiveDelta.textDelta(session: active, attemptId: "a1", blockId: "b1", chunk: "First", replace: true, incomplete: false))
        bridge.apply(LiveDelta.textDelta(session: active, attemptId: "a1", blockId: "b2", chunk: "Second", replace: true, incomplete: false))
        XCTAssertEqual(bridge.live.text, "First\n\nSecond")

        bridge.apply(LiveDelta.textDelta(session: active, attemptId: "a1", blockId: "b1", chunk: " part", replace: false, incomplete: false))
        XCTAssertEqual(bridge.live.text, "First part\n\nSecond")

        bridge.apply(LiveDelta.previewCleared(session: active))
        XCTAssertTrue(bridge.live.isEmpty)
    }

    func testResendDoesNotOverwriteUnrelatedComposerDraft() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.draftText = "unsent work in progress"
        await bridge.resend(text: "retry failed message")
        XCTAssertEqual(
            bridge.draftText,
            "unsent work in progress",
            "resending a failed message must not destroy the user's current composer draft"
        )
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

    func testSessionCreateResolveAgentIdPrefersExplicitSelectionOverInitial() {
        let both = ["agent-a", "agent-b"]

        XCTAssertEqual(
            SessionCreateView.resolveAgentId(selected: "agent-b", initial: "agent-a", onlineAgentIds: both),
            "agent-b"
        )
        XCTAssertEqual(
            SessionCreateView.resolveAgentId(selected: nil, initial: "agent-a", onlineAgentIds: both),
            "agent-a"
        )
        XCTAssertNil(
            SessionCreateView.resolveAgentId(selected: nil, initial: nil, onlineAgentIds: both)
        )
        XCTAssertEqual(
            SessionCreateView.resolveAgentId(selected: nil, initial: nil, onlineAgentIds: ["agent-a"]),
            "agent-a"
        )
        XCTAssertEqual(
            SessionCreateView.resolveAgentId(selected: "offline-agent", initial: "agent-a", onlineAgentIds: both),
            "agent-a"
        )
    }

    func testSessionRowsCarryResolvedAgentAndWorkspaceMetadata() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let hostId = try XCTUnwrap(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let row = try XCTUnwrap(bridge.sessionRows.first { $0.sessionId == "session-idle" })
        XCTAssertEqual(row.agentName, "DSH")
        XCTAssertEqual(row.agentOrigin, "dsh")
        XCTAssertEqual(row.workspaceName, "whalerein")
        XCTAssertEqual(row.instanceId, "agent-1")
    }

    func testUnavailableErrorCodeMapsToUnavailableNotInternalError() {
        XCTAssertEqual(AppStateBridge.appErrorCode(.unavailable), .unavailable)
    }

    func testCloseFollowedImmediatelyByOpenKeepsTargetConversationOpen() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        for _ in 0..<5 {
            bridge.closeConversation()
            await bridge.openConversation(
                hostId: "host-local",
                sessionId: "session-idle",
                title: "Idle"
            )
            XCTAssertEqual(bridge.openHostId, "host-local")
            XCTAssertEqual(bridge.openSessionId, "session-idle")
            XCTAssertNotEqual(bridge.conversation?.status, .idle)
        }
    }

    func testSendClearsDraftAndBumpsScrollNonce() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let initialNonce = bridge.scrollToBottomNonce
        bridge.draftText = "hello from ios"
        await bridge.send(delivery: .send)
        XCTAssertEqual(bridge.draftText, "")
        XCTAssertEqual(bridge.scrollToBottomNonce, initialNonce + 1)
        XCTAssertNil(bridge.conversationActionError)
    }

    func testAuthErrorCodesMapToSecurity() {
        XCTAssertEqual(AppStateBridge.appErrorCode(.unauthorized), .security)
        XCTAssertEqual(AppStateBridge.appErrorCode(.authenticationRequired), .security)
        XCTAssertEqual(AppStateBridge.appErrorCode(.authorizationExpired), .security)
    }

    func testCloseConversationClearsDraftText() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.draftText = "unsent draft"
        bridge.closeConversation()
        XCTAssertEqual(bridge.draftText, "")
    }

    func testPauseConversationWaitsForInFlightLifecycleAction() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        await bridge.openConversation(hostId: "host-local", sessionId: "session-idle", title: "Idle")
        XCTAssertEqual(bridge.conversation?.availability, .live)
        bridge.draftText = "draft behind a lifecycle action"

        // Hold the serial lifecycle slot with an action that has not settled.
        var gate: CheckedContinuation<Void, Never>?
        let gated = Task { @MainActor in
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                gate = continuation
            }
        }
        bridge.conversationLifecycleTask = gated

        let pause = Task { await bridge.pauseConversation() }
        try await Task.sleep(for: .milliseconds(200))

        // An unserialized pause would already have flushed the draft and paused
        // Core while the preceding lifecycle action still held the slot.
        XCTAssertEqual(
            bridge.conversation?.availability,
            .live,
            "pause must wait for the in-flight lifecycle action instead of interleaving with it"
        )
        XCTAssertNil(
            try bridge.readDraft(hostId: "host-local", sessionId: "session-idle"),
            "pause must not flush the draft before the in-flight lifecycle action settles"
        )

        gate?.resume()
        await pause.value

        XCTAssertEqual(
            bridge.conversation?.availability,
            .reconnecting,
            "pause must stop the watch once the preceding lifecycle action has settled"
        )
        XCTAssertEqual(
            try bridge.readDraft(hostId: "host-local", sessionId: "session-idle"),
            "draft behind a lifecycle action"
        )
    }
}
