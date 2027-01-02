// Bucket `04-conversation` golden snapshots: conversation chrome, connection
// status, transcript rows, tool lines, working preview and whole screens.
//
// Every class owns one component group so `--only Conversation` re-runs the
// bucket seconds-fast. Rows use explicit `TimelineItem` fixtures; the Core JSON
// fixture bridge supplies only disclosure/live-preview state.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

// MARK: - Connection status indicator

@MainActor
final class ConversationBucketConnectionStatusSnapshots: XCTestCase {
    func test_healthy() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.healthy(agentCount: 2)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "healthy"
        )
    }

    func test_degraded() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.degraded(agentCount: 1)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "degraded"
        )
    }

    func test_connecting() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.connecting),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "connecting"
        )
    }

    func test_reconnecting() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.reconnecting),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "reconnecting"
        )
    }

    func test_syncing() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.syncing),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "syncing"
        )
    }

    func test_hostOfflineCached() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.hostOffline(cached: true)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "host-offline-cached"
        )
    }

    func test_hostOfflineUncached() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.hostOffline(cached: false)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "host-offline-uncached"
        )
    }

    func test_agentOfflineNamed() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.agentOffline(name: "DSH laptop")),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "agent-offline-named"
        )
    }

    func test_agentOfflineUnnamed() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.agentOffline(name: nil)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "agent-offline-unnamed"
        )
    }

    func test_terminalCode() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.terminal(code: "authorization_revoked")),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "terminal"
        )
    }

    func test_healthy_dark() {
        assertSnapshotView(
            ConversationFixtures.connectionStatusSurface(.healthy(agentCount: 2)),
            bucket: .conversation,
            kind: .component,
            component: "connection-status",
            state: "healthy",
            variant: .dark
        )
    }
}

// MARK: - Tool lines

@MainActor
final class ConversationBucketToolLineSnapshots: XCTestCase {
    func test_preparing() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-preparing",
                    name: "bash",
                    summary: "Waiting for approval to run the suite",
                    state: .preparing
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "preparing",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_running() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-running",
                    name: "grep",
                    summary: "Searching for availability projections",
                    state: .running
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "running",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_succeeded() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-succeeded",
                    name: "read_file",
                    summary: "Views/ConversationView.swift",
                    state: .succeeded
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "succeeded",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_failed() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-failed",
                    name: "bash",
                    summary: "swift test --filter Snapshot (exit 1)",
                    state: .failed
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "failed",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_interrupted() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-interrupted",
                    name: "bash",
                    summary: "RECORD_SNAPSHOTS=1 ./repo test",
                    state: .interrupted
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "interrupted",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_abandoned() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-abandoned",
                    name: "edit_file",
                    summary: "Views/MessageRowViews.swift",
                    state: .abandoned
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "abandoned",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_unknown() {
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-unknown",
                    name: "bash",
                    summary: "Legacy tool activity without a state",
                    state: .unknown
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "unknown",
            canvas: CGSize(width: 393, height: 96)
        )
    }

    func test_outputExpanded() throws {
        let bridge = try ConversationFixtures.makeBridge()
        let stepId = "tool-step-expanded"
        bridge.expandedBlockIds.insert(stepId)
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                ToolLine(
                    callId: "call-output",
                    name: "bash",
                    summary: "RECORD_SNAPSHOTS=1 ./repo test ios-snapshot",
                    state: .succeeded,
                    output: ConversationFixtures.toolOutputSample,
                    stepId: stepId,
                    bridge: bridge
                )
            ),
            bucket: .conversation,
            kind: .component,
            component: "tool-line",
            state: "output-expanded",
            canvas: CGSize(width: 393, height: 240)
        )
    }
}

// MARK: - Message rows

@MainActor
final class ConversationBucketMessageRowSnapshots: XCTestCase {
    func test_userPlain() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userTextItem(),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "plain",
            canvas: CGSize(width: 393, height: 168)
        )
    }

    func test_userWithAttachment() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userAttachmentItem(),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "with-attachment",
            canvas: CGSize(width: 393, height: 244)
        )
    }

    func test_userPending() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userTextItem(
                    id: "item-user-pending",
                    text: "Record the references and verify twice.",
                    state: .pending
                ),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "pending",
            canvas: CGSize(width: 393, height: 168)
        )
    }

    func test_userFailed() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userTextItem(
                    id: "item-user-failed",
                    text: "Verify the snapshot bucket again.",
                    state: .failed
                ),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "failed",
            canvas: CGSize(width: 393, height: 168)
        )
    }

    func test_userUncertain() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userTextItem(
                    id: "item-user-uncertain",
                    text: "Check whether the attachment upload landed.",
                    state: .uncertain
                ),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "uncertain",
            canvas: CGSize(width: 393, height: 168)
        )
    }

    func test_assistantMarkdown() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.assistantMarkdownItem(),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "markdown",
            canvas: CGSize(width: 393, height: 420),
            settle: .async(seconds: 0.4)
        )
    }

    func test_assistantNotice() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.assistantNoticeItem(),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "notice",
            canvas: CGSize(width: 393, height: 240),
            settle: .async(seconds: 0.3)
        )
    }

    func test_retryAndTurnFailedNotices() throws {
        let bridge = try ConversationFixtures.makeBridge()
        let items = ConversationFixtures.retryAndTurnFailedItems()
        let surface = ConversationFixtures.paddedSurface(
            VStack(alignment: .leading, spacing: 10) {
                ForEach(items, id: \.itemId) { item in
                    MessageRowView(
                        bridge: bridge,
                        item: item,
                        reasoningVisible: true,
                        hostId: ConversationFixtures.hostId,
                        sessionId: ConversationFixtures.sessionId,
                        showsTimeDivider: false,
                        isTurnEnd: false
                    )
                    .fixedSize(horizontal: false, vertical: true)
                }
            }
        )
        assertSnapshotView(
            surface,
            bucket: .conversation,
            kind: .component,
            component: "message-row-notice",
            state: "retry-and-turn-failed",
            canvas: CGSize(width: 393, height: 92),
            settle: .async(seconds: 0.2)
        )
    }

    func test_assistantWorkCollapsed() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.assistantWorkItem(),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "work-collapsed",
            canvas: CGSize(width: 393, height: 240)
        )
    }

    func test_assistantWorkExpanded() throws {
        let bridge = try ConversationFixtures.makeBridge()
        for id in ConversationFixtures.workExpansionIds() {
            bridge.expandedBlockIds.insert(id)
        }
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.assistantWorkItem(),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "work-expanded",
            canvas: CGSize(width: 393, height: 540)
        )
    }

    func test_assistantMarkdown_dark() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.assistantMarkdownItem(),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "markdown",
            variant: .dark,
            canvas: CGSize(width: 393, height: 420),
            settle: .async(seconds: 0.4)
        )
    }

    func test_assistantUserPlain_largeFont() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.userTextItem(
                    id: "item-user-largefont",
                    text: "Summarize the failing snapshot tests in this workspace."
                ),
                bridge: bridge
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-user",
            state: "plain",
            variant: .largeFont,
            canvas: CGSize(width: 393, height: 260)
        )
    }

    func test_assistantTurnEndFooter() throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            ConversationFixtures.messageRowSurface(
                item: ConversationFixtures.item(
                    id: "item-assistant-footer",
                    role: .assistant,
                    blocks: [
                        ConversationFixtures.block(
                            "item-assistant-footer-text",
                            .text(text: "Recording completed and both verifies matched.")
                        )
                    ],
                    offsetMs: 4_000,
                    turnDurationMs: 12_000
                ),
                bridge: bridge,
                isTurnEnd: true
            ),
            bucket: .conversation,
            kind: .component,
            component: "message-row-assistant",
            state: "turn-end-footer",
            canvas: CGSize(width: 393, height: 180),
            settle: .async(seconds: 0.3)
        )
    }
}

// MARK: - Working preview

@MainActor
final class ConversationBucketWorkingPreviewSnapshots: XCTestCase {
    func test_runningTools() throws {
        let bridge = try ConversationFixtures.makeBridge(running: true)
        bridge.apply(
            .reasoningDelta(
                session: ConversationFixtures.sessionRef,
                attemptId: "attempt-1",
                blockId: "preview-reasoning",
                chunk: "Checking the transcript layout before recording.",
                replace: false,
                incomplete: false
            )
        )
        bridge.apply(
            .toolDelta(
                session: ConversationFixtures.sessionRef,
                attemptId: "attempt-1",
                callId: "call-running",
                name: "bash",
                summary: "RECORD_SNAPSHOTS=1 ./repo test ios-snapshot",
                state: .running,
                progress: nil,
                failureCode: nil
            )
        )
        bridge.apply(
            .textDelta(
                session: ConversationFixtures.sessionRef,
                attemptId: "attempt-1",
                blockId: "preview-text",
                chunk: "I will record the references first.",
                replace: false,
                incomplete: false
            )
        )
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                WorkingPreviewView(bridge: bridge)
            ),
            bucket: .conversation,
            kind: .component,
            component: "working-preview",
            state: "running-tools",
            canvas: CGSize(width: 393, height: 340),
            settle: .async(seconds: 0.4)
        )
    }

    func test_thinking() throws {
        let bridge = try ConversationFixtures.makeBridge(running: true)
        bridge.apply(
            .reasoningDelta(
                session: ConversationFixtures.sessionRef,
                attemptId: "attempt-2",
                blockId: "preview-reasoning",
                chunk: ConversationFixtures.reasoningSample,
                replace: false,
                incomplete: false
            )
        )
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                WorkingPreviewView(bridge: bridge)
            ),
            bucket: .conversation,
            kind: .component,
            component: "working-preview",
            state: "thinking",
            canvas: CGSize(width: 393, height: 200),
            settle: .async(seconds: 0.3)
        )
    }

    func test_interrupted() throws {
        let bridge = try ConversationFixtures.makeBridge()
        bridge.apply(
            .textDelta(
                session: ConversationFixtures.sessionRef,
                attemptId: "attempt-3",
                blockId: "preview-text",
                chunk: "The reply stopped before its final paragraph.",
                replace: false,
                incomplete: true
            )
        )
        assertSnapshotView(
            ConversationFixtures.paddedSurface(
                WorkingPreviewView(bridge: bridge)
            ),
            bucket: .conversation,
            kind: .component,
            component: "working-preview",
            state: "interrupted",
            canvas: CGSize(width: 393, height: 220),
            settle: .async(seconds: 0.3)
        )
    }
}

// MARK: - History header

@MainActor
final class ConversationBucketHistoryHeaderSnapshots: XCTestCase {
    func test_canLoadOlder() async throws {
        var messages: [[String: Any]] = []
        for index in 0..<60 {
            messages.append([
                "id": "item-history-\(index)",
                "role": index.isMultiple(of: 2) ? "user" : "assistant",
                "text": "History item \(index)",
                "at": ConversationFixtures.fixedUnixMs + Int64(index) * 1_000,
            ])
        }
        let bridge = try ConversationFixtures.makeBridge(
            messages: messages,
            pagedHistory: true
        )
        await bridge.loadOlderHistory()
        let canLoadOlder = await ConversationFixtures.waitUntil {
            bridge.conversation?.history.canLoadOlder == true
        }
        XCTAssertTrue(canLoadOlder, "paged fixture must report an older continuation")
        assertSnapshotView(
            ConversationHistoryHeaderView(bridge: bridge),
            bucket: .conversation,
            kind: .component,
            component: "conversation-history-header",
            state: "can-load-older",
            canvas: CGSize(width: 393, height: 120)
        )
    }

    func test_errorWithRetry() async throws {
        let bridge = try ConversationFixtures.makeBridge(
            messages: [
                [
                    "id": "item-short-1",
                    "role": "user",
                    "text": "Show the older transcript.",
                    "at": ConversationFixtures.fixedUnixMs,
                ],
                [
                    "id": "item-short-2",
                    "role": "assistant",
                    "text": "The window starts here.",
                    "at": ConversationFixtures.fixedUnixMs + 1_000,
                ],
            ],
            shortHistory: true
        )
        await bridge.loadOlderHistory()
        await bridge.loadOlderHistory()
        let surfacedError = await ConversationFixtures.waitUntil {
            bridge.conversation?.history.error != nil
        }
        XCTAssertTrue(surfacedError, "the short-history fixture must surface an older-page error")
        assertSnapshotView(
            ConversationHistoryHeaderView(bridge: bridge),
            bucket: .conversation,
            kind: .component,
            component: "conversation-history-header",
            state: "error-retry",
            canvas: CGSize(width: 393, height: 160)
        )
    }
}

// MARK: - Whole screens

@MainActor
final class ConversationBucketScreenSnapshots: XCTestCase {
    private func screen(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: ConversationFixtures.hostId,
                sessionId: ConversationFixtures.sessionId,
                sessionTitle: ConversationFixtures.sessionTitle,
                reasoningVisible: true,
                isCached: false
            )
        }
    }

    func test_liveTranscript() async throws {
        let bridge = try ConversationFixtures.makeBridge(
            messages: ConversationFixtures.transcriptMessages()
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-transcript",
            state: "live",
            settle: .async(seconds: 0.9)
        )
    }

    func test_longOverflowTranscript() async throws {
        let base = ConversationFixtures.transcriptMessages()
        var messages: [[String: Any]] = []
        for round in 0..<3 {
            for (index, item) in base.enumerated() {
                var copy = item
                copy["id"] = "item-long-\(round)-\(index)"
                copy["at"] = ConversationFixtures.fixedUnixMs + Int64(round * 60_000 + index * 1_000)
                messages.append(copy)
            }
        }
        let bridge = try ConversationFixtures.makeBridge(messages: messages)
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-transcript",
            state: "long-overflow",
            settle: .async(seconds: 0.9)
        )
    }

    func test_emptyConversation() async throws {
        let bridge = try ConversationFixtures.makeBridge()
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-empty",
            state: "empty",
            settle: .async(seconds: 0.6)
        )
    }

    func test_loadingConversation() async throws {
        // No open session: `ConversationView` resolves no matching conversation
        // and renders its loading state with a "Connecting…" subtitle.
        let bridge = try ConversationFixtures.makeBridge(emptyConversation: true)
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-loading",
            state: "loading",
            settle: .async(seconds: 0.6)
        )
    }

    func test_reconnectingConversation() async throws {
        let bridge = try ConversationFixtures.makeBridge(
            messages: ConversationFixtures.transcriptMessages()
        )
        await bridge.pauseConversation()
        let reconnecting = await ConversationFixtures.waitUntil {
            bridge.conversation?.availability == .reconnecting
        }
        XCTAssertTrue(reconnecting, "pausing must project the reconnecting availability")
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-reconnecting",
            state: "reconnecting",
            settle: .async(seconds: 0.9)
        )
    }

    func test_syncingConversation() async throws {
        var messages = ConversationFixtures.transcriptMessages()
        // The cached transcript is visible and the online baseline never lands,
        // so the page is `Live` and still aligning (the Syncing state).
        messages.append([
            "id": "short-3",
            "role": "assistant",
            "text": "Older transcript window still aligning.",
            "at": ConversationFixtures.fixedUnixMs + 4_000,
        ])
        // Pre-parse the committed assistant bodies so the mounted transcript
        // paints them from the committed-document cache on the first frame.
        // Without this, a loaded simulator can capture the screen after the
        // pending page lands but before the detached markdown parses finish,
        // leaving blank assistant bodies.
        for message in messages
        where message["role"] as? String == "assistant" && message["tool"] == nil {
            guard let text = message["text"] as? String else { continue }
            _ = StreamMarkdownEngine.parse(text, options: defaultMarkdownParseOptions())
        }
        let bridge = try ConversationFixtures.makeBridge(
            messages: messages,
            cachedHistory: true,
            historyPending: true
        )
        await bridge.openConversation(
            hostId: ConversationFixtures.hostId,
            sessionId: ConversationFixtures.sessionId,
            title: ConversationFixtures.sessionTitle
        )
        // Syncing becomes true as soon as availability is Live and the history is
        // still aligning — before the pending cached page installs its
        // continuation. Capture only after both the Syncing state and the
        // "Load Earlier Messages" affordance are projected, so a loaded simulator
        // cannot race the local-cache frame (has_more == false, no button) against
        // the pending-online page (has_more == true, button visible).
        let awaitingContinuation = await ConversationFixtures.waitUntil {
            guard let conversation = bridge.conversation else { return false }
            return conversation.connectionPresentation == .syncing
                && conversation.history.hasMore
                && conversation.history.canLoadOlder
        }
        let snapshotState = bridge.conversation
        XCTAssertTrue(
            awaitingContinuation,
            "the syncing snapshot must wait for a syncing page whose cached transcript has the pending online continuation installed (hasMore && canLoadOlder); got connection=\(String(describing: snapshotState?.connectionPresentation)), hasMore=\(String(describing: snapshotState?.history.hasMore)), canLoadOlder=\(String(describing: snapshotState?.history.canLoadOlder)), loading=\(String(describing: snapshotState?.history.loading)), cached=\(String(describing: snapshotState?.history.cached))"
        )
        XCTAssertTrue(
            snapshotState?.history.cached == true,
            "the syncing frame must show the cached transcript while the authoritative online page is still pending"
        )
        XCTAssertTrue(
            snapshotState?.history.hasMore == true
                && snapshotState?.history.canLoadOlder == true
                && snapshotState?.history.loading == false,
            "the Load Earlier Messages header requires a settled continuation (hasMore, canLoadOlder, not loading) before capture"
        )
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-syncing",
            state: "syncing",
            settle: .async(seconds: 0.9)
        )
    }

    func test_unavailableConversation() async throws {
        let bridge = try ConversationFixtures.makeBridge(historyRevoked: true)
        await bridge.openConversation(
            hostId: ConversationFixtures.hostId,
            sessionId: ConversationFixtures.sessionId,
            title: ConversationFixtures.sessionTitle
        )
        let failed = await ConversationFixtures.waitUntil {
            bridge.conversation?.status == .failed
        }
        XCTAssertTrue(failed, "a revoked history read must surface the unavailable screen")
        assertSnapshotView(
            screen(bridge),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-unavailable",
            state: "unavailable",
            settle: .async(seconds: 0.6)
        )
    }
}

// MARK: - Next-review navigation capsule

@MainActor
final class ConversationBucketNextReviewSnapshots: XCTestCase {
    /// Core projects another Host session waiting on the user; the conversation
    /// toolbar renders the production workbench with the "Needs review" capsule
    /// in the navigation bar.
    func test_nextReviewCapsule() throws {
        let runtime = try ConversationFixtures.attentionWorkbenchRuntime()
        let target = try XCTUnwrap(
            runtime.bridge?.conversation?.nextAttentionSession,
            "the fixture must project another Host session awaiting the user"
        )
        XCTAssertEqual(target.title, ConversationFixtures.nextAttentionTitle)
        XCTAssertEqual(target.session.hostId, ConversationFixtures.hostId)
        XCTAssertEqual(target.session.sessionId, ConversationFixtures.nextAttentionSessionId)
        assertSnapshotView(
            RootSessionPaneView(runtime: runtime),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-next-review",
            state: "attention-capsule",
            settle: .async(seconds: 0.9)
        )
    }

    /// The regular-width workbench keeps the labelled capsule next to the create
    /// button in the detail navigation bar.
    func test_nextReviewCapsuleIpad() throws {
        let runtime = try ConversationFixtures.attentionWorkbenchRuntime()
        assertSnapshotView(
            RootSessionPaneView(runtime: runtime),
            bucket: .conversation,
            kind: .screen,
            component: "conversation-next-review",
            state: "attention-capsule",
            variant: .ipad,
            settle: .async(seconds: 0.9)
        )
    }
}
