// Regression tests for conversation-scoped in-flight state, failed-resend
// preservation, running-delivery parity, capped history headers, and
// Host-scoped Agent names.

import XCTest
@testable import WhaleRein
import WhaleReinMobile

private struct TestScopedDispatchError: Error {}

@MainActor
final class ConversationScopedStateTests: XCTestCase {
    private func waitUntil(
        timeout: TimeInterval = 2,
        _ predicate: @MainActor () -> Bool
    ) async -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while !predicate() {
            if Date() >= deadline { return false }
            await Task.yield()
            try? await Task.sleep(nanoseconds: 5_000_000)
        }
        return true
    }

    func testSendInAnotherSessionDoesNotBlockTheVisibleComposer() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try XCTUnwrap(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let rowA = try XCTUnwrap(bridge.sessionRows.first { $0.sessionId == "session-a" })
        await bridge.openConversation(
            hostId: rowA.hostId,
            sessionId: rowA.sessionId,
            title: rowA.title
        )

        var releaseA: CheckedContinuation<Void, Never>?
        var aStarted = false
        var bStarted = false
        bridge.beforeScopedDispatch = { action, target in
            guard case .sendMessage = action else { return }
            if target.session.sessionId == "session-a", !aStarted {
                aStarted = true
                await withCheckedContinuation { releaseA = $0 }
            } else if target.session.sessionId == "session-b" {
                bStarted = true
            }
        }
        defer { bridge.beforeScopedDispatch = nil }

        bridge.draftText = "send from A"
        let sendA = Task { await bridge.send(delivery: .send) }
        let gotA = await waitUntil { aStarted && releaseA != nil }
        XCTAssertTrue(gotA, "A's send must reach the gated dispatch")
        XCTAssertTrue(bridge.isSending(hostId: hostId, sessionId: "session-a"))
        XCTAssertFalse(
            bridge.isSending(hostId: hostId, sessionId: "session-b"),
            "A's in-flight send must not mark B as sending"
        )

        await bridge.openConversation(
            hostId: hostId,
            sessionId: "session-b",
            title: ""
        )
        XCTAssertFalse(
            bridge.isSending(in: bridge.conversation?.session),
            "an empty B must not be treated as sending because A is busy"
        )
        bridge.draftText = "send from B"
        let sendB = Task { await bridge.send(delivery: .send) }
        let gotB = await waitUntil { bStarted }
        XCTAssertTrue(gotB, "B's send must not be blocked while A is in flight")

        releaseA?.resume()
        await sendA.value
        await sendB.value
        XCTAssertFalse(bridge.isSending(hostId: hostId, sessionId: "session-a"))
        XCTAssertFalse(bridge.isSending(hostId: hostId, sessionId: "session-b"))
    }

    func testApprovalBusyStateIsItemScoped() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let approvalId = try XCTUnwrap(bridge.conversation?.approvals.first?.approvalId)

        var releaseFirst: CheckedContinuation<Void, Never>?
        var firstStarted = false
        var secondDispatched = false
        bridge.beforeScopedDispatch = { action, _ in
            guard case .approve(let id) = action else { return }
            if id == approvalId, !firstStarted {
                firstStarted = true
                await withCheckedContinuation { releaseFirst = $0 }
            } else if id == "another-approval" {
                secondDispatched = true
            }
        }
        defer { bridge.beforeScopedDispatch = nil }

        let first = Task { await bridge.resolveApproval(id: approvalId, allow: true) }
        let started = await waitUntil { firstStarted && releaseFirst != nil }
        XCTAssertTrue(started)
        XCTAssertTrue(bridge.isResolvingApproval(approvalId))
        XCTAssertFalse(
            bridge.isResolvingApproval("another-approval"),
            "another approval card must not be disabled by this in-flight item"
        )

        let second = Task { await bridge.resolveApproval(id: "another-approval", allow: true) }
        let dispatched = await waitUntil { secondDispatched }
        XCTAssertTrue(
            dispatched,
            "a different approval must dispatch while the first is in flight"
        )

        releaseFirst?.resume()
        await first.value
        await second.value
        XCTAssertFalse(bridge.isResolvingApproval(approvalId))
    }

    func testQuestionBusyStateIsBatchScoped() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let batchId = try XCTUnwrap(bridge.conversation?.questions.batches.first?.batchId)

        var releaseFirst: CheckedContinuation<Void, Never>?
        var firstStarted = false
        var secondDispatched = false
        bridge.beforeScopedDispatch = { action, _ in
            guard case .answerQuestions(let id, _) = action else { return }
            if id == batchId, !firstStarted {
                firstStarted = true
                await withCheckedContinuation { releaseFirst = $0 }
            } else if id == "another-batch" {
                secondDispatched = true
            }
        }
        defer { bridge.beforeScopedDispatch = nil }

        let first = Task { await bridge.answerQuestions(batchId: batchId, answers: []) }
        let started = await waitUntil { firstStarted && releaseFirst != nil }
        XCTAssertTrue(started)
        XCTAssertTrue(bridge.isSubmittingQuestion(batchId))
        XCTAssertFalse(bridge.isSubmittingQuestion("another-batch"))

        let second = Task {
            await bridge.answerQuestions(batchId: "another-batch", answers: [])
        }
        let dispatched = await waitUntil { secondDispatched }
        XCTAssertTrue(
            dispatched,
            "a different question batch must dispatch while the first is in flight"
        )

        releaseFirst?.resume()
        await first.value
        await second.value
        XCTAssertFalse(bridge.isSubmittingQuestion(batchId))
    }

    func testFailedResendKeepsFailedBubbleAndExistingDraft() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try XCTUnwrap(bridge.conversation)
        let failedId = try XCTUnwrap(snapshot.timeline.first?.itemId)
        snapshot.timeline[0].state = .failed
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))
        bridge.draftText = "new work in progress"

        var discarded = false
        bridge.beforeScopedDispatch = { action, _ in
            switch action {
            case .discardLocalItem(let itemId) where itemId == failedId:
                discarded = true
                if var current = bridge.conversation {
                    current.timeline.removeAll { $0.itemId == failedId }
                    current.revision += 1
                    bridge.apply(.conversation(current))
                }
            case .sendMessage:
                throw TestScopedDispatchError()
            default:
                break
            }
        }
        defer { bridge.beforeScopedDispatch = nil }

        await bridge.resend(itemId: failedId, text: "old failed text")

        XCTAssertFalse(
            discarded,
            "resend must not discard the failed bubble before the replacement is accepted"
        )
        XCTAssertTrue(
            bridge.conversation?.timeline.contains { $0.itemId == failedId } ?? false,
            "a failed resend must leave the failed text recoverable"
        )
        XCTAssertEqual(
            bridge.draftText,
            "new work in progress",
            "the user's different composer draft must be preserved"
        )
    }

    func testResendWhileRunningUsesConfiguredDelivery() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        bridge.defaultRunningDelivery = .steer
        var sentDelivery: AppDeliveryChoice?
        bridge.beforeScopedDispatch = { action, _ in
            if case .sendMessage(_, let delivery) = action {
                sentDelivery = delivery
                throw TestScopedDispatchError()
            }
        }
        defer { bridge.beforeScopedDispatch = nil }

        await bridge.resend(text: "retry while running")

        XCTAssertEqual(
            sentDelivery,
            .steer,
            "resend while running must use the same running-delivery policy as the composer"
        )
    }

    func testWindowCappedHeaderShowsWithoutOlderPage() {
        let capped = HistoryView(
            loading: false,
            cached: false,
            hasMore: false,
            canLoadOlder: false,
            complete: true,
            windowCapped: true,
            error: nil
        )
        XCTAssertTrue(
            TranscriptHistoryHeaderVisibility.shows(history: capped, timelineIsEmpty: false),
            "a capped window needs its explanation row even when hasMore is false"
        )
        XCTAssertFalse(
            TranscriptHistoryHeaderVisibility.shows(history: capped, timelineIsEmpty: true)
        )

        let normal = HistoryView(
            loading: false,
            cached: false,
            hasMore: false,
            canLoadOlder: false,
            complete: true,
            windowCapped: false,
            error: nil
        )
        XCTAssertFalse(
            TranscriptHistoryHeaderVisibility.shows(history: normal, timelineIsEmpty: false)
        )
    }

    func testAgentNameUsesOwningHostCatalog() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let hostId = try XCTUnwrap(bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        let agent = try XCTUnwrap(bridge.agents(for: hostId).first)

        XCTAssertEqual(
            bridge.agentName(forInstanceId: agent.agentId, hostId: hostId),
            agent.name
        )
        XCTAssertNil(
            bridge.agentName(forInstanceId: agent.agentId, hostId: "host-other"),
            "details for another Host must not borrow this Host's Agent name"
        )
    }
}
