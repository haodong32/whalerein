// Regression tests for conversation-scoped in-flight state, Core-owned resend
// forwarding, capped history headers, and Host-scoped Agent names.

import SwiftUI
import UIKit
import XCTest
@testable import WhaleRein
import WhaleReinMobile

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
        bridge.dispatchInterceptor = { action, target in
            guard case .sendMessage = action, let target else { return false }
            if target.session.sessionId == "session-a", !aStarted {
                aStarted = true
                await withCheckedContinuation { releaseA = $0 }
            } else if target.session.sessionId == "session-b" {
                bStarted = true
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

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
        bridge.dispatchInterceptor = { action, _ in
            guard case .approve(let id) = action else { return false }
            if id == approvalId, !firstStarted {
                firstStarted = true
                await withCheckedContinuation { releaseFirst = $0 }
            } else if id == "another-approval" {
                secondDispatched = true
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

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
        bridge.dispatchInterceptor = { action, _ in
            guard case .answerQuestions(let id, _) = action else { return false }
            if id == batchId, !firstStarted {
                firstStarted = true
                await withCheckedContinuation { releaseFirst = $0 }
            } else if id == "another-batch" {
                secondDispatched = true
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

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

    func testResendForwardsOneCoreIntentWithoutShellDerivation() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        var forwarded: [String] = []
        bridge.dispatchInterceptor = { action, _ in
            switch action {
            case .resendMessage: forwarded.append("resend")
            case .sendMessage: forwarded.append("send")
            case .discardLocalItem: forwarded.append("discard")
            default: break
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

        await bridge.resend(itemId: "local-1", text: "  retry while running  ")

        XCTAssertEqual(
            forwarded,
            ["resend"],
            "resend must forward one intent: Core owns the delivery rule, the failed-row discard and the draft recovery"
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

    func testSyncingSubtitleGraceDefersOnlyFromHealthy() {
        XCTAssertTrue(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: .healthy(agentCount: nil),
                to: .syncing
            )
        )
        XCTAssertTrue(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: .degraded(agentCount: nil),
                to: .syncing
            )
        )
        XCTAssertFalse(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: nil,
                to: .syncing
            ),
            "initial opening in Syncing must surface immediately"
        )
        XCTAssertFalse(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: .reconnecting,
                to: .syncing
            ),
            "progressing from Reconnecting into Syncing must surface immediately"
        )
        XCTAssertFalse(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: .connecting,
                to: .syncing
            )
        )
        XCTAssertFalse(
            ConversationSubtitlePresentation.shouldDeferSyncing(
                from: .syncing,
                to: .healthy(agentCount: nil)
            )
        )
        XCTAssertEqual(
            ConversationSubtitlePresentation.displayedPresentation(
                current: .healthy(agentCount: nil),
                incoming: .syncing,
                gracePending: false
            ),
            .healthy(agentCount: nil),
            "must hold the healthy subtitle on the synchronous frame before .task(id:) arms gracePending"
        )
        XCTAssertEqual(
            ConversationSubtitlePresentation.displayedPresentation(
                current: .reconnecting,
                incoming: .syncing,
                gracePending: false
            ),
            .syncing
        )
    }

    func testSteadySubtitlePrefersAgentNameAndFallsBackToHostName() {
        XCTAssertEqual(
            ConversationSubtitlePresentation.steadySubtitle(
                agentName: "  Claude Code ",
                hostDisplayName: "Mac Studio"
            ),
            "Claude Code"
        )
        XCTAssertEqual(
            ConversationSubtitlePresentation.steadySubtitle(
                agentName: "   ",
                hostDisplayName: "Mac Studio"
            ),
            "Mac Studio"
        )
        XCTAssertEqual(
            ConversationSubtitlePresentation.steadySubtitle(
                agentName: nil,
                hostDisplayName: "Mac Studio"
            ),
            "Mac Studio"
        )
        XCTAssertNil(
            ConversationSubtitlePresentation.steadySubtitle(agentName: nil, hostDisplayName: "  ")
        )
    }

    func testNavigationSubtitleTogglePreservesWrappedViewIdentity() {
        final class Counter {
            var makes = 0
        }
        struct IdentityProbe: UIViewRepresentable {
            let counter: Counter
            func makeUIView(context: Context) -> UIView {
                counter.makes += 1
                return UIView()
            }
            func updateUIView(_ uiView: UIView, context: Context) {}
        }
        struct Host: View {
            let subtitle: String?
            let counter: Counter
            var body: some View {
                NavigationStack {
                    IdentityProbe(counter: counter)
                        .navigationTitle("Session")
                        .inlineNavigationTitle()
                        .navigationSubtitleIfPresent(subtitle)
                }
            }
        }

        let counter = Counter()
        let controller = UIHostingController(rootView: Host(subtitle: "Syncing", counter: counter))
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 390, height: 844))
        window.rootViewController = controller
        window.makeKeyAndVisible()
        controller.view.layoutIfNeeded()
        XCTAssertEqual(counter.makes, 1)

        controller.rootView = Host(subtitle: nil, counter: counter)
        controller.view.layoutIfNeeded()
        controller.rootView = Host(subtitle: "Syncing", counter: counter)
        controller.view.layoutIfNeeded()
        controller.rootView = Host(subtitle: "Claude Code", counter: counter)
        controller.view.layoutIfNeeded()

        XCTAssertEqual(
            counter.makes,
            1,
            "toggling navigationSubtitleIfPresent between non-nil and nil must never recreate the wrapped view"
        )
    }
}
