// Deterministic fixtures for bucket `04-conversation`.
//
// Owned by `bucket-04`. Every value here is explicit: the seeded Core fixtures
// use a fixed `now_unix_ms`, authored timestamps derive from the harness clock,
// and no fixture reads the wall clock or the random generator.
//
// Component rows (`MessageRowView`, `ToolLine`, `WorkingPreviewView`) need an
// `AppStateBridge` for disclosure state and live preview state only. The bridge
// is built from Core's JSON fixture backend so the views run against the same
// projection shape as the app; the timeline/row values themselves are built by
// these builders, not driven by async app state machines.

import Foundation
import SwiftUI
import WhaleReinMobile

@testable import WhaleRein

@MainActor
enum ConversationFixtures {
    static let hostId = "host-conversation-fixture"
    static let sessionId = "session-conversation-fixture"

    /// 2026-01-01T00:00:00Z, the harness reference clock.
    static let fixedUnixMs: Int64 = 1_767_225_600_000

    static var sessionRef: SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    static let sessionTitle = "Golden snapshot review"
    /// Another session of the same Host that needs user confirmation.
    static let nextAttentionSessionId = "session-conversation-attention"
    static let nextAttentionTitle = "Investigate flake"
    /// Navigation title of the open conversation in the capsule snapshot. Kept
    /// short so the compact iPhone navigation bar fits the capsule next to the
    /// create button instead of collapsing both into the overflow menu.
    static let attentionSessionTitle = "Release checklist"

    // MARK: - Bridges

    /// A bridge over a seeded conversation for the fixture session.
    ///
    /// `messages` seeds committed history text/tool messages; the component
    /// suites never rely on those messages and build their own timeline items.
    static func makeBridge(
        messages: [[String: Any]] = [],
        running: Bool = false,
        pagedHistory: Bool = false,
        shortHistory: Bool = false,
        cachedHistory: Bool = false,
        historyPending: Bool = false,
        historyRevoked: Bool = false,
        emptyConversation: Bool = false,
        nextAttentionTitle: String? = nil
    ) throws -> AppStateBridge {
        var spec: [String: Any] = [
            "host_id": hostId,
            "active_session": emptyConversation ? "" : sessionId,
            "sessions": [],
            "conversation": messages,
            "now_unix_ms": fixedUnixMs,
            "running": running,
            "paged_history": pagedHistory,
            "short_history": shortHistory,
            "cached_history": cachedHistory,
            "history_pending": historyPending,
            "session_history_revoked": historyRevoked,
        ]
        if let nextAttentionTitle {
            // A second Host-scoped session waiting on the user is what Core
            // projects as `nextAttentionSession`; the open session is excluded.
            spec["sessions"] = [
                sessionSummary(sessionId: sessionId, title: attentionSessionTitle, updatedMs: fixedUnixMs),
                sessionSummary(
                    sessionId: nextAttentionSessionId,
                    title: nextAttentionTitle,
                    updatedMs: fixedUnixMs - 60_000,
                    needsConfirmation: true
                ),
            ]
        }
        if emptyConversation {
            // An unset active session must not leak a stale seed; keep the
            // conversation array empty in that case.
            spec["conversation"] = []
            spec["running"] = false
        }
        let data = try JSONSerialization.data(withJSONObject: spec, options: [.sortedKeys])
        return try AppStateBridge.fixture(String(decoding: data, as: UTF8.self))
    }

    /// Committed transcript for whole-screen snapshots. Markdown is committed
    /// (no streaming parse), so the render settles synchronously.
    static func transcriptMessages() -> [[String: Any]] {
        [
            [
                "id": "item-user-1",
                "role": "user",
                "text": "Summarize the failing snapshot tests in this workspace.",
                "at": fixedUnixMs,
            ],
            [
                "id": "item-assistant-1",
                "role": "assistant",
                "text": """
                    ## Snapshot review

                    Two suites need attention before review:

                    1. `ConversationScreenSnapshots` re-records the transcript.
                    2. `ConnectionStatusSnapshots` still misses the terminal code.

                    > Record once, then verify twice for determinism.
                    """,
                "at": fixedUnixMs + 1_000,
            ],
            [
                "id": "item-user-2",
                "role": "user",
                "text": "Run the recording command again after the fix.",
                "at": fixedUnixMs + 2_000,
            ],
            [
                "id": "item-assistant-2",
                "role": "assistant",
                "text": "Recording completed",
                "at": fixedUnixMs + 3_000,
                "tool": [
                    "name": "bash",
                    "summary": "RECORD_SNAPSHOTS=1 ./repo test ios-snapshot",
                    "state": "succeeded",
                ],
            ],
        ]
    }

    /// One Host session row for the fixture spec. Only the identity, title,
    /// timestamps and confirmation flag matter to the projections under test.
    static func sessionSummary(
        sessionId: String,
        title: String,
        updatedMs: Int64,
        needsConfirmation: Bool = false
    ) -> [String: Any] {
        [
            "session_id": sessionId,
            "title": title,
            "cwd": "/work/whalerein",
            "created_at_unix_ms": updatedMs - 1_000,
            "updated_at_unix_ms": updatedMs,
            "running": false,
            "agent_available": true,
            "blank": false,
            "parent_session_id": "",
            "origin": "native",
            "history_cursor": "",
            "queued_prompts": 0,
            "archived": false,
            "instance_id": "agent-1",
            "needs_confirmation": needsConfirmation,
        ]
    }

    // MARK: - Next-review workbench

    /// Runtime shell for the conversation navigation-bar snapshot. The thin
    /// root shell wraps the fixture bridge with its conversation already
    /// selected, so `RootSessionPaneView` renders the production workbench and
    /// the toolbar capsule without running a launch restore.
    static func attentionWorkbenchRuntime() throws -> AppRuntime {
        let bridge = try makeBridge(
            messages: transcriptMessages(),
            nextAttentionTitle: nextAttentionTitle
        )
        let runtime = RootBucketFixtures.runtime(bridge: bridge)
        runtime.rootState = .ready
        runtime.didFinishLaunchRestore = true
        runtime.conversation = AppRuntime.ActiveConversation(
            hostId: hostId,
            sessionId: sessionId,
            title: attentionSessionTitle
        )
        return runtime
    }

    // MARK: - Timeline item builders

    static func block(_ id: String, _ payload: BlockPayload, streaming: Bool = false) -> TimelineBlock {
        TimelineBlock(blockId: id, streaming: streaming, payload: payload)
    }

    static func item(
        id: String,
        role: ItemRole,
        state: ItemState = .committed,
        blocks: [TimelineBlock],
        isWorkOnly: Bool = false,
        offsetMs: Int64 = 0,
        turnDurationMs: UInt64? = nil
    ) -> TimelineItem {
        TimelineItem(
            itemId: id,
            role: role,
            state: state,
            blocks: blocks,
            authoredAtUnixMs: fixedUnixMs + offsetMs,
            attemptId: nil,
            clientId: nil,
            operationId: role == .user ? "operation-" + id : nil,
            turnDurationMs: turnDurationMs,
            isWorkOnly: isWorkOnly
        )
    }

    static func userTextItem(
        id: String = "item-user-plain",
        text: String = "Summarize the failing snapshot tests in this workspace.",
        state: ItemState = .committed
    ) -> TimelineItem {
        item(
            id: id,
            role: .user,
            state: state,
            blocks: [block("\(id)-text", .text(text: text))]
        )
    }

    static func userAttachmentItem(
        id: String = "item-user-attachment",
        text: String = "Here is the acceptance note for this bucket.",
        state: ItemState = .committed
    ) -> TimelineItem {
        item(
            id: id,
            role: .user,
            state: state,
            blocks: [
                block("\(id)-text", .text(text: text)),
                block(
                    "\(id)-attachment",
                    .attachment(
                        mediaType: "text/markdown",
                        name: "golden-snapshot-acceptance-notes.md",
                        size: 18_432,
                        available: true,
                        reference: "attachment-04-1",
                        cacheKey: "",
                        width: 0,
                        height: 0,
                        localPath: nil
                    )
                ),
            ]
        )
    }

    static let markdownSample = """
        ## Fix the snapshot target

        The suite now renders **deterministic** views:

        - record the reference once
        - verify twice before review

        Use `RECORD_SNAPSHOTS=1` and inspect the exported PNGs.
        """

    static func assistantMarkdownItem(id: String = "item-assistant-markdown") -> TimelineItem {
        item(
            id: id,
            role: .assistant,
            blocks: [block("\(id)-text", .text(text: markdownSample))],
            offsetMs: 1_000
        )
    }

    static func assistantNoticeItem(id: String = "item-assistant-notice") -> TimelineItem {
        item(
            id: id,
            role: .assistant,
            blocks: [
                block("\(id)-text", .text(text: "The Host resumed the previous turn automatically.")),
                block(
                    "\(id)-notice",
                    .notice(
                        category: "turn",
                        state: "resumed",
                        summary: "Connection restored; the interrupted turn resumed from its last committed step.",
                        count: nil
                    )
                ),
            ],
            offsetMs: 2_000
        )
    }

    static func retryAndTurnFailedItems() -> [TimelineItem] {
        [
            item(
                id: "item-retry-collapsed",
                role: .notice,
                blocks: [
                    block(
                        "item-retry-collapsed:notice",
                        .notice(
                            category: "RETRY",
                            state: "STARTED",
                            summary: "Model request retry started (5)",
                            count: 5
                        )
                    ),
                ],
                offsetMs: 2_000
            ),
            item(
                id: "item-turn-failed",
                role: .notice,
                blocks: [
                    block(
                        "item-turn-failed:notice",
                        .notice(
                            category: "TURN",
                            state: "FAILED",
                            summary: "Turn failed",
                            count: nil
                        )
                    ),
                ],
                offsetMs: 2_500
            ),
        ]
    }

    static let reasoningSample = """
        The acceptance target has two failures: the transcript screen drifts by one pixel and the \
        connection indicator lost its terminal code. Recording both references once and verifying \
        twice proves determinism without hiding a layout regression.
        """

    static let toolOutputSample = """
        $ RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --only Conversation
        Recorded 38 snapshots.
        """

    static func assistantWorkItem(
        id: String = "item-assistant-work",
        toolState: ToolRunState = .succeeded
    ) -> TimelineItem {
        item(
            id: id,
            role: .assistant,
            blocks: [
                block("\(id)-reasoning", .reasoning(text: reasoningSample)),
                block(
                    "\(id)-tool-1",
                    .tool(
                        callId: "call-bash-1",
                        name: "bash",
                        summary: "RECORD_SNAPSHOTS=1 ./repo test ios-snapshot",
                        state: toolState,
                        progress: nil,
                        failureCode: nil,
                        output: toolOutputSample,
                        questions: [],
                        attachments: []
                    )
                ),
                block(
                    "\(id)-tool-2",
                    .tool(
                        callId: "call-read-2",
                        name: "read_file",
                        summary: "Support/SnapshotHarness.swift",
                        state: .succeeded,
                        progress: nil,
                        failureCode: nil,
                        output: nil,
                        questions: [],
                        attachments: []
                    )
                ),
            ],
            isWorkOnly: true,
            offsetMs: 3_000,
            turnDurationMs: 42_000
        )
    }

    /// Work-step block ids used by `TurnWorkDisclosure` / `CollapsibleReasoningStep`.
    static func workExpansionIds(itemId: String = "item-assistant-work") -> [String] {
        [itemId, "\(itemId):r:\(itemId)-reasoning", "\(itemId):t:\(itemId)-tool-1"]
    }

    static func toolItem(
        id: String,
        name: String,
        summary: String?,
        state: ToolRunState,
        output: String? = nil
    ) -> TimelineItem {
        item(
            id: id,
            role: .assistant,
            blocks: [
                block(
                    "\(id)-tool",
                    .tool(
                        callId: "call-\(id)",
                        name: name,
                        summary: summary,
                        state: state,
                        progress: nil,
                        failureCode: state == .failed ? "command_failed" : nil,
                        output: output,
                        questions: [],
                        attachments: []
                    )
                )
            ],
            isWorkOnly: true
        )
    }

    // MARK: - Surfaces

    /// Matches `SmokeSnapshots` exactly so the three references created by the
    /// infra smoke suite stay valid.
    static func connectionStatusSurface(_ presentation: SessionConnectionPresentation) -> some View {
        ConnectionStatusIndicator(presentation: presentation)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .padding(20)
    }

    static func paddedSurface<Content: View>(_ content: Content) -> some View {
        content
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    static func messageRowSurface(
        item: TimelineItem,
        bridge: AppStateBridge,
        reasoningVisible: Bool = true,
        isTurnEnd: Bool = false,
        isActiveWorkStep: Bool = false,
        precedingWorkBlocks: [TimelineBlock] = []
    ) -> some View {
        MessageRowView(
            bridge: bridge,
            item: item,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            showsTimeDivider: false,
            isTurnEnd: isTurnEnd,
            isActiveWorkStep: isActiveWorkStep,
            precedingWorkBlocks: precedingWorkBlocks
        )
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    // MARK: - Async helpers

    @MainActor
    static func waitUntil(
        timeout: TimeInterval = 3,
        _ predicate: @MainActor () -> Bool
    ) async -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while !predicate() {
            if Date() >= deadline { return false }
            await Task.yield()
            try? await Task.sleep(nanoseconds: 2_000_000)
        }
        return true
    }
}
