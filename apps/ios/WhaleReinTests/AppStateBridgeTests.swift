import XCTest
@testable import WhaleRein
import WhaleReinMobile

@MainActor
private final class DefaultHostGate {
    private var continuation: CheckedContinuation<Void, Never>?

    var isWaiting: Bool { continuation != nil }

    func wait() async {
        await withCheckedContinuation { continuation in
            self.continuation = continuation
        }
    }

    func release() {
        continuation?.resume()
        continuation = nil
    }
}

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

    func testMessageCommittedPrunesCommittedToolCallIds() throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        let active = SessionRef(hostId: "host-local", sessionId: "session-running")

        bridge.apply(
            .toolDelta(
                session: active,
                attemptId: "attempt-1",
                callId: "call-1",
                name: "bash",
                summary: "ls",
                state: .running,
                progress: nil,
                failureCode: nil
            )
        )
        bridge.apply(
            .toolDelta(
                session: active,
                attemptId: "attempt-1",
                callId: "call-2",
                name: "read",
                summary: "main.rs",
                state: .running,
                progress: nil,
                failureCode: nil
            )
        )
        let committedItem = TimelineItem(
            itemId: "tool-item-1",
            role: .tool,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "b1",
                    streaming: false,
                    payload: .tool(
                        callId: "call-1",
                        name: "bash",
                        summary: "ls",
                        state: .succeeded,
                        progress: nil,
                        failureCode: nil,
                        output: nil,
                        questions: [],
                        attachments: []
                    )
                )
            ],
            authoredAtUnixMs: 100,
            attemptId: "attempt-1",
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: true
        )
        bridge.apply(.messageCommitted(session: active, item: committedItem))
        XCTAssertEqual(bridge.live.tools.map(\.callId), ["call-2"])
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
        XCTAssertNil(
            bridge.conversation?.draft,
            "Core-owned resend must not write a composer draft when the text stays in the transcript"
        )
    }

    func testSetDefaultRunningDeliveryForwardsAndProjectsIntoCore() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        var forwarded: [AppDeliveryChoice] = []
        bridge.actionObserver = { action in
            if case .setDefaultRunningDelivery(let delivery) = action {
                forwarded.append(delivery)
            }
        }
        defer { bridge.actionObserver = nil }

        await bridge.setDefaultRunningDelivery(.steer)

        XCTAssertEqual(forwarded, [.steer], "the shell forwards the configured preference")
        XCTAssertEqual(
            bridge.conversation?.delivery.running,
            .steer,
            "the composer renders Core's running projection"
        )
        XCTAssertEqual(
            bridge.conversation?.delivery.idle,
            .send,
            "the composer renders Core's idle projection"
        )
    }

    func testResendForwardsTheCoreResendIntent() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var forwarded: (text: String, itemId: String?)?
        bridge.dispatchInterceptor = { action, _ in
            if case .resendMessage(let text, let itemId) = action {
                forwarded = (text, itemId)
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

        await bridge.resend(itemId: "local-1", text: "  retry me  ")

        XCTAssertEqual(forwarded?.text, "retry me", "the shell trims the retried text once")
        XCTAssertEqual(forwarded?.itemId, "local-1", "the failed row identity is forwarded to Core")
    }

    func testDefaultHostSelectionReportsFailure() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")

        let code = await bridge.selectDefaultHost("missing-host")

        XCTAssertEqual(code, .notFound)
    }

    func testConcurrentDefaultHostSelectionsCoalesceToTheNewestIntent() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let gate = DefaultHostGate()
        var arrivals: [String] = []
        bridge.defaultHostSelectionRequestObserver = { arrivals.append($0) }
        bridge.dispatchInterceptor = { action, _ in
            if case .selectDefaultHost(let hostId) = action, hostId == "missing-host" {
                await gate.wait()
            }
            return false
        }

        let superseded = Task { await bridge.selectDefaultHost("missing-host") }
        while arrivals.count < 1 { await Task.yield() }
        while !gate.isWaiting { await Task.yield() }
        let latest = Task { await bridge.selectDefaultHost("host-local") }
        while arrivals.count < 2 { await Task.yield() }

        gate.release()
        let supersededCode = await superseded.value
        let latestCode = await latest.value

        XCTAssertNil(
            supersededCode,
            "a superseded selection must not surface its stale error"
        )
        XCTAssertNil(latestCode)
        XCTAssertEqual(bridge.shell?.defaultHost, "host-local")
    }

    func testStaleActionErrorDoesNotSurfaceAfterTheRouteMoves() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let open = try XCTUnwrap(bridge.conversation?.session)
        let moved = SessionRef(hostId: open.hostId, sessionId: "session-other")
        bridge.conversationRoute = moved

        await bridge.resolveApproval(id: "missing-approval", allow: true)

        XCTAssertNil(
            bridge.conversationActionError,
            "a failure for the old route must not surface on the new one"
        )
    }

    func testSendAfterRouteMovePersistsDraftForTheOriginalSession() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let original = try XCTUnwrap(bridge.conversation?.session)
        bridge.draftText = "draft for the original session"
        bridge.conversationRoute = SessionRef(
            hostId: original.hostId,
            sessionId: "session-other"
        )

        await bridge.send(delivery: .send)

        XCTAssertEqual(
            bridge.draftText,
            "",
            "the moved-to route's composer must not inherit the old session's text"
        )
        XCTAssertEqual(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId),
            "draft for the original session",
            "the cleared draft must be restored for the session that owned it"
        )
    }

    func testUnknownScenarioReportsATypedCode() {
        XCTAssertThrowsError(try AppStateBridge.scenario("missing")) { error in
            XCTAssertEqual((error as? FfiError)?.code, .unknownScenario)
            XCTAssertEqual(error.coreErrorCode, .unknownScenario)
        }
    }

    func testRetainedCreateFallbackReturnsTheRetainedSessionId() throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try XCTUnwrap(bridge.shell?.hosts.first?.hostId)
        var management = try XCTUnwrap(bridge.sessionManagement)
        management.revision += 1
        management.create.sessionId = nil
        management.retainedMutation = AppRetainedMutation(
            kind: "create",
            mutation: .create,
            hostId: hostId,
            sessionId: "session-retained"
        )
        bridge.apply(.sessionManagement(management))

        XCTAssertEqual(bridge.retainedMutation?.sessionId, "session-retained")
        XCTAssertEqual(
            bridge.retainedSessionId(kind: "create", hostId: hostId),
            "session-retained"
        )
        XCTAssertNil(
            bridge.retainedSessionId(kind: "create", hostId: "other-host")
        )
        XCTAssertNil(
            bridge.retainedSessionId(kind: "fork", hostId: hostId)
        )
    }

    private func settledPairing(_ bridge: AppStateBridge) async -> PairingSnapshot? {
        for _ in 0..<400 {
            if let pairing = bridge.shell?.pairing, pairing.outcome != nil {
                return pairing
            }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return bridge.shell?.pairing
    }

    private func promptedPairing(_ bridge: AppStateBridge) async -> PairingSnapshot? {
        for _ in 0..<400 {
            if let pairing = bridge.shell?.pairing, pairing.prompt != nil {
                return pairing
            }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return bridge.shell?.pairing
    }

    func testPairingPromptAndApprovalCrossTheShellProjection() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        try await bridge.submitPairing(
            uri: "whalerein://pair?v=1&access=https%3A%2F%2Faccess.example&host=host-local&token=fixturetoken1234"
        )
        let promptedSnapshot = await promptedPairing(bridge)
        let prompted = try XCTUnwrap(promptedSnapshot)
        let prompt = try XCTUnwrap(prompted.prompt)
        XCTAssertEqual(prompt.hostId, "host-local")
        XCTAssertEqual(prompt.fingerprint, String(repeating: "ab", count: 32))
        XCTAssertFalse(prompt.fingerprintDisplay.isEmpty)
        XCTAssertEqual(Double(prompt.expiresAtUnixMs) / 1000, 1_700_000_620, accuracy: 0.001)
        XCTAssertNotNil(bridge.shell?.pairing.prompt)

        await bridge.decidePairing(
            approved: true,
            expectedFingerprint: prompt.fingerprint
        )
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.hostId, "host-local")
        XCTAssertNil(pairing.outcome?.code)
        XCTAssertNil(pairing.outcome?.failure)
    }

    func testPairingDeclineReportsCancelled() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        try await bridge.submitPairing(
            uri: "whalerein://pair?v=1&access=https%3A%2F%2Faccess.example&host=host-local&token=fixturetoken1234"
        )
        _ = await promptedPairing(bridge)
        await bridge.decidePairing(approved: false, expectedFingerprint: nil)
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.code, "cancelled")
        XCTAssertEqual(pairing.outcome?.failure, .cancelled)
        XCTAssertNil(pairing.outcome?.hostId)
    }

    func testPairingCancelClearsThePendingPrompt() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        try await bridge.submitPairing(
            uri: "whalerein://pair?v=1&access=https%3A%2F%2Faccess.example&host=host-local&token=fixturetoken1234"
        )
        _ = await promptedPairing(bridge)
        await bridge.cancelPairing()
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertEqual(pairing.outcome?.code, "cancelled")
        XCTAssertEqual(pairing.outcome?.failure, .cancelled)
    }

    func testPairingParseFailureIsProjectedWithATypedFailure() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        // A parse failure is a projection, never a dispatch error: the shell
        // renders one typed terminal outcome.
        try await bridge.submitPairing(uri: "")
        let settled = await settledPairing(bridge)
        let pairing = try XCTUnwrap(settled)
        XCTAssertNil(pairing.prompt)
        XCTAssertNil(pairing.outcome?.hostId)
        XCTAssertEqual(pairing.outcome?.code, "invitation_empty")
        XCTAssertEqual(pairing.outcome?.failure, .empty)
        XCTAssertFalse(pairing.loading)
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

    func testUnavailableErrorCodeRendersUnavailableCopy() {
        XCTAssertEqual(ErrorCode.unavailable.errorKey, .errorUnavailable)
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

    func testCloseFollowedImmediatelyByOpenStillPersistsTheClosingDraft() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        await bridge.openConversation(
            hostId: "host-local",
            sessionId: "session-idle",
            title: "Idle"
        )
        bridge.draftText = "typed just before leaving"

        // Leaving and immediately opening another session in the same runloop
        // turn must not drop the text: the closing draft belongs to the session
        // being left, not to the lifecycle task generation the open supersedes.
        bridge.closeConversation()
        await bridge.openConversation(
            hostId: "host-local",
            sessionId: "session-idle",
            title: "Idle"
        )

        XCTAssertEqual(
            try bridge.readDraft(hostId: "host-local", sessionId: "session-idle"),
            "typed just before leaving"
        )
    }

    func testCommittingACompletionProjectsCoreCaretWithTheRewrittenDraft() async throws {
        let bridge = try AppStateBridge.scenario("picker.completion-at")
        let conversation = try XCTUnwrap(bridge.conversation)
        XCTAssertNotNil(conversation.completion, "the scenario seeds an open popup")

        // What Core publishes after the commit: the popup closes, the draft is
        // rewritten and the caret lands after the inserted reference.
        var committed = conversation
        committed.revision = conversation.revision + 1
        committed.completion = nil
        committed.draft = "please review @README.md done"
        committed.draftCursorUtf16 = 28
        bridge.apply(.conversation(committed))

        XCTAssertEqual(bridge.draftText, "please review @README.md done")
        XCTAssertEqual(
            bridge.pendingDraftCursorUTF16,
            28,
            "the rewritten draft must carry Core's caret, not jump to the end"
        )
    }

    func testASecondOpenOfTheInFlightTargetDoesNotReopenIt() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        var opens = 0
        let dispatched = expectation(description: "first open dispatched")
        bridge.actionObserver = { action in
            if case .openConversation = action {
                opens += 1
                dispatched.fulfill()
            }
        }
        defer { bridge.actionObserver = nil }

        let first = bridge.startOpeningConversation(
            hostId: "host-local",
            sessionId: "session-a",
            title: "Alpha task"
        )
        // Wait until Core has actually received the first open; a tap arriving
        // now must join it, not cancel it and reopen the same session.
        await fulfillment(of: [dispatched], timeout: 5)
        let second = bridge.startOpeningConversation(
            hostId: "host-local",
            sessionId: "session-a",
            title: "Alpha task"
        )
        await second.value
        await first.value

        XCTAssertEqual(opens, 1, "a second open of the in-flight target must join it")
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

    func testAuthErrorCodesRenderSecurityCopy() {
        XCTAssertEqual(ErrorCode.unauthorized.errorKey, .errorSecurity)
        XCTAssertEqual(ErrorCode.authenticationRequired.errorKey, .errorSecurity)
        XCTAssertEqual(ErrorCode.authorizationExpired.errorKey, .errorAuthorizationExpired)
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

    func testOpeningAgainAfterAPauseIsNotMistakenForAnInFlightOpen() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        await bridge.openConversation(hostId: "host-local", sessionId: "session-idle", title: "Idle")
        XCTAssertEqual(bridge.conversation?.availability, .live)

        await bridge.pauseConversation()
        XCTAssertEqual(bridge.conversation?.availability, .reconnecting)

        // The pause has finished; its task must not keep the lifecycle marker, or
        // the next open joins a task that will never run and the page stays
        // reconnecting with no dispatch.
        await bridge.openConversation(hostId: "host-local", sessionId: "session-idle", title: "Idle")
        XCTAssertEqual(
            bridge.conversation?.availability,
            .live,
            "a finished pause must not be treated as an in-flight open"
        )
    }

    func testProjectionWaitResolvesOnThePushedSnapshot() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var shell = try XCTUnwrap(bridge.shell)
        let baseline = shell.revision
        let waiter = Task { @MainActor in
            await bridge.waitForPushedProjection(timeout: .seconds(2)) {
                (bridge.shell?.revision ?? 0) > baseline
            }
        }
        await Task.yield()

        shell.revision = baseline + 1
        bridge.apply(.shell(shell))

        let satisfied = await waiter.value
        XCTAssertTrue(satisfied, "the push itself must resume the one-shot waiter")
    }

    func testProjectionWaitTimesOutWithoutAPush() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let settled = await bridge.waitForPushedProjection(timeout: .milliseconds(50)) {
            false
        }
        XCTAssertFalse(
            settled,
            "a wait that never sees a satisfying push must settle on its bounded timeout"
        )
    }

    func testProjectionWaitSettlesWhenCancelled() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let waiter = Task { @MainActor in
            await bridge.waitForPushedProjection(timeout: .seconds(10)) { false }
        }
        await Task.yield()
        waiter.cancel()
        let settled = await waiter.value
        XCTAssertFalse(settled, "cancellation must release the waiter instead of stranding it")
    }

    func testScenarioSeedsInitialDraftTextAndInlineTokenRanges() throws {
        let bridge = try AppStateBridge.scenario("picker.draft-mixed-attachments")
        XCTAssertEqual(bridge.draftText, "/review Please check the attached logs")
        XCTAssertEqual(bridge.composerInlineTokenRanges, [NSRange(location: 0, length: 7)])
    }

    func testApplyComposerCompletionSyncsProjectedDraftTextForSlashAndAt() async throws {
        let slashBridge = try AppStateBridge.scenario("picker.completion-slash")
        XCTAssertEqual(slashBridge.draftText, "/re")
        XCTAssertTrue(slashBridge.composerInlineTokenRanges.isEmpty)

        slashBridge.applyComposerCompletion("skill-review")
        let slashSettled = await slashBridge.waitForPushedProjection(timeout: .seconds(2)) {
            slashBridge.conversation?.completion == nil
        }
        XCTAssertTrue(slashSettled)
        await Task.yield()
        XCTAssertEqual(slashBridge.draftText, "/review ")
        XCTAssertEqual(slashBridge.composerInlineTokenRanges, [NSRange(location: 0, length: 7)])

        let atBridge = try AppStateBridge.scenario("picker.completion-at")
        XCTAssertEqual(atBridge.draftText, "please review @read")
        XCTAssertTrue(atBridge.composerInlineTokenRanges.isEmpty)
        let itemId = try XCTUnwrap(atBridge.composerCompletionPresentation?.items.first?.id)
        atBridge.applyComposerCompletion(itemId)
        let atSettled = await atBridge.waitForPushedProjection(timeout: .seconds(2)) {
            atBridge.conversation?.completion == nil
        }
        XCTAssertTrue(atSettled)
        await Task.yield()
        XCTAssertEqual(atBridge.draftText, "please review @README.md ")
        XCTAssertEqual(atBridge.composerInlineTokenRanges, [NSRange(location: 14, length: 10)])
        XCTAssertTrue(atBridge.composerDraftItems.isEmpty)
    }

    func testSubsequentConversationSnapshotDoesNotOverwriteActiveDraftText() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.draftText = "user still typing"
        var next = try XCTUnwrap(bridge.conversation)
        next.revision += 1
        next.draft = "stale debounced echo"
        bridge.apply(.conversation(next))

        XCTAssertEqual(
            bridge.draftText,
            "user still typing",
            "a later snapshot must not clobber active typing with a stale debounced draft"
        )
    }

    func testBug75_updateComposerCursorSerializesAndCoalescesLatestWins() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var started: [(String, UInt32)] = []
        var inFlight = 0
        var maxConcurrent = 0

        bridge.dispatchInterceptor = { action, _ in
            guard case let .updateComposerCursor(text, cursor) = action else { return false }
            started.append((text, cursor))
            inFlight += 1
            maxConcurrent = max(maxConcurrent, inFlight)
            defer { inFlight -= 1 }
            if started.count == 1 {
                await gate.wait()
            }
            return true
        }

        bridge.updateComposerCursor(text: "@a", cursorUTF16: 2)
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting, "first cursor update should enter Core")

        bridge.updateComposerCursor(text: "@ab", cursorUTF16: 3)
        bridge.updateComposerCursor(text: "", cursorUTF16: 0)
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            maxConcurrent,
            1,
            "updateComposerCursor must never dispatch concurrently into Core"
        )
        XCTAssertEqual(started.count, 1, "newer cursor updates must wait while one is in flight")

        gate.release()
        for _ in 0..<30 where started.count < 2 {
            await Task.yield()
        }

        XCTAssertEqual(started.map(\.0), ["@a", ""], "intermediate cursor updates must coalesce latest-wins")
        XCTAssertEqual(started.map(\.1), [2, 0])
    }

    func testBug75_searchRemoteBrowserSerializesAndCoalescesLatestWins() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var queries: [String] = []
        var inFlight = 0
        var maxConcurrent = 0

        bridge.dispatchInterceptor = { action, _ in
            guard case let .remoteBrowser(action: .search(query)) = action else { return false }
            queries.append(query)
            inFlight += 1
            maxConcurrent = max(maxConcurrent, inFlight)
            defer { inFlight -= 1 }
            if queries.count == 1 {
                await gate.wait()
            }
            return true
        }

        bridge.searchRemoteBrowser("a")
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        bridge.searchRemoteBrowser("ab")
        bridge.searchRemoteBrowser("abc")
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            maxConcurrent,
            1,
            "searchRemoteBrowser must never dispatch concurrently into Core"
        )
        XCTAssertEqual(queries, ["a"])

        gate.release()
        for _ in 0..<30 where queries.count < 2 {
            await Task.yield()
        }

        XCTAssertEqual(queries, ["a", "abc"], "intermediate search queries must coalesce latest-wins")
    }

    func testBug75_dismissComposerCompletionWaitsForInFlightCursorUpdate() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .updateComposerCursor(text, _):
                events.append("cursor.start:\(text)")
                if text == "@a" {
                    await gate.wait()
                }
                events.append("cursor.end:\(text)")
                return true
            case .dismissComposerCompletion:
                events.append("dismiss")
                return true
            default:
                return false
            }
        }

        bridge.updateComposerCursor(text: "@a", cursorUTF16: 2)
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        // Queue another cursor update that should be dropped by dismiss.
        bridge.updateComposerCursor(text: "@ab", cursorUTF16: 3)
        bridge.dismissComposerCompletion()
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["cursor.start:@a"],
            "dismissComposerCompletion must not dispatch concurrently while an updateComposerCursor is in flight"
        )

        gate.release()
        for _ in 0..<30 where !events.contains("dismiss") {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["cursor.start:@a", "cursor.end:@a", "dismiss"],
            "in-flight cursor update must finish before dismiss dispatches, and queued cursor updates must be dropped"
        )
    }

    func testBug75_applyComposerCompletionWaitsForInFlightCursorUpdate() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .updateComposerCursor(text, _):
                events.append("cursor.start:\(text)")
                if text == "@a" {
                    await gate.wait()
                }
                events.append("cursor.end:\(text)")
                return true
            case let .applyComposerCompletion(itemId):
                events.append("apply:\(itemId)")
                return true
            default:
                return false
            }
        }

        bridge.updateComposerCursor(text: "@a", cursorUTF16: 2)
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        bridge.updateComposerCursor(text: "@ab", cursorUTF16: 3)
        bridge.applyComposerCompletion("item-1")
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["cursor.start:@a"],
            "applyComposerCompletion must not dispatch concurrently while an updateComposerCursor is in flight"
        )

        gate.release()
        for _ in 0..<30 where !events.contains("apply:item-1") {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["cursor.start:@a", "cursor.end:@a", "apply:item-1"],
            "in-flight cursor update must finish before applyComposerCompletion dispatches"
        )
    }

    func testBug75_closeRemoteBrowserWaitsForInFlightSearch() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .remoteBrowser(action: .search(query)):
                events.append("search.start:\(query)")
                if query == "a" {
                    await gate.wait()
                }
                events.append("search.end:\(query)")
                return true
            case .remoteBrowser(action: .close):
                events.append("close")
                return true
            default:
                return false
            }
        }

        bridge.searchRemoteBrowser("a")
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        bridge.searchRemoteBrowser("ab")
        bridge.closeRemoteBrowser()
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["search.start:a"],
            "closeRemoteBrowser must not dispatch concurrently while a search is in flight"
        )

        gate.release()
        for _ in 0..<30 where !events.contains("close") {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["search.start:a", "search.end:a", "close"],
            "in-flight search must finish before closeRemoteBrowser dispatches, and queued searches must be dropped"
        )
    }

    func testBug75_applyRemoteBrowserSelectionWaitsForInFlightSearch() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .remoteBrowser(action: .search(query)):
                events.append("search.start:\(query)")
                if query == "a" {
                    await gate.wait()
                }
                events.append("search.end:\(query)")
                return true
            case .remoteBrowser(action: .applySelection):
                events.append("applySelection")
                return true
            default:
                return false
            }
        }

        bridge.searchRemoteBrowser("a")
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        bridge.searchRemoteBrowser("ab")
        let applyTask = Task { await bridge.applyRemoteBrowserSelection() }
        for _ in 0..<10 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["search.start:a"],
            "applyRemoteBrowserSelection must not dispatch concurrently while a search is in flight"
        )

        gate.release()
        await applyTask.value

        XCTAssertEqual(
            events,
            ["search.start:a", "search.end:a", "applySelection"],
            "in-flight search must finish before applyRemoteBrowserSelection dispatches, and queued searches must be dropped"
        )
    }

    func testFinalRev_dismissComposerCompletionSupersededByNewCursorUpdate() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .updateComposerCursor(text, cursorUtf16):
                events.append("cursor.start:\(text):\(cursorUtf16)")
                if text == "@a" {
                    await gate.wait()
                }
                events.append("cursor.end:\(text):\(cursorUtf16)")
                return true
            case .dismissComposerCompletion:
                events.append("dismiss")
                return true
            default:
                return false
            }
        }

        bridge.updateComposerCursor(text: "@a", cursorUTF16: 2)
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        // Dismiss while `@a` is in flight, then type a newer cursor update before `@a` finishes.
        bridge.dismissComposerCompletion()
        bridge.updateComposerCursor(text: "@new", cursorUTF16: 4)
        for _ in 0..<10 {
            await Task.yield()
        }

        gate.release()
        for _ in 0..<40 where !events.contains("cursor.end:@new:4") {
            await Task.yield()
        }
        // Yield extra turns to ensure any stale deferred dismiss task would have fired.
        for _ in 0..<20 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["cursor.start:@a:2", "cursor.end:@a:2", "cursor.start:@new:4", "cursor.end:@new:4"],
            "superseded dismissComposerCompletion must not wipe out a newer updateComposerCursor"
        )
    }

    func testFinalRev_closeRemoteBrowserSupersededByNewOpen() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let gate = DefaultHostGate()
        var events: [String] = []

        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case let .remoteBrowser(action: .search(query)):
                events.append("search.start:\(query)")
                if query == "a" {
                    await gate.wait()
                }
                events.append("search.end:\(query)")
                return true
            case .remoteBrowser(action: .close):
                events.append("close")
                return true
            case let .remoteBrowser(action: .open(hostId, _, _, _, _)):
                events.append("open:\(hostId)")
                return true
            default:
                return false
            }
        }

        bridge.searchRemoteBrowser("a")
        for _ in 0..<20 where !gate.isWaiting {
            await Task.yield()
        }
        XCTAssertTrue(gate.isWaiting)

        // Close while search `"a"` is in flight, then reopen before `"a"` finishes.
        bridge.closeRemoteBrowser()
        bridge.openRemoteBrowser(hostId: "host-1", mode: .multiSelectReference)
        for _ in 0..<10 {
            await Task.yield()
        }

        gate.release()
        for _ in 0..<40 where !events.contains("open:host-1") {
            await Task.yield()
        }
        for _ in 0..<20 {
            await Task.yield()
        }

        XCTAssertEqual(
            events,
            ["search.start:a", "search.end:a", "open:host-1"],
            "superseded closeRemoteBrowser must not fire after a newer openRemoteBrowser"
        )
    }
}
