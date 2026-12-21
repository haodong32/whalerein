// Deterministic fixture builders for bucket `05-composer-controls`.
//
// Owned by the `05-composer-controls` bucket agent. The composer/approval/
// question/queue views all render from `AppStateBridge`, so the fixtures build
// a real Core controller from a JSON `FixtureSpec` through
// `AppStateBridge.fixture(_:)`. Every value is fixed: the reference instant is
// 2026-01-01T00:00:00Z and nothing reads the wall clock, the system locale or
// the random generator.
//
// Views are rendered from these bridges; the suite never drives a long async
// app-state machine. The only async step is the single `openConversation`
// dispatch used to reach the terminal `unavailable` availability, which is the
// same seeded-session failure path a cold app launch takes.

import Foundation
import SwiftUI
import WhaleReinMobile

@testable import WhaleRein

enum ComposerSnapshotFixtures {
    static let hostId = "host-composer"
    static let sessionId = "session-composer"
    static let otherSessionId = "session-composer-other"

    /// 2026-01-01T00:00:00Z, matching `SnapshotFixtures.fixedNow`.
    static let nowUnixMs: Int64 = 1_767_225_600_000

    static let multilineDraft = """
        Review the diff in ConversationView+Chrome.swift, then confirm the \
        connection indicator states and run the iOS snapshot gate again.
        """

    // MARK: - Fixture spec

    static func session(
        id: String = sessionId,
        title: String = "Composer controls session",
        running: Bool = false,
        updatedAtUnixMs: Int64 = nowUnixMs
    ) -> [String: Any] {
        [
            "session_id": id,
            "title": title,
            "cwd": "/work/whalerein",
            "created_at_unix_ms": updatedAtUnixMs - 1_000,
            "updated_at_unix_ms": updatedAtUnixMs,
            "running": running,
            "agent_available": true,
            "blank": false,
            "parent_session_id": "",
            "origin": "native",
            "history_cursor": "",
            "queued_prompts": 0,
            "archived": false,
            "instance_id": "agent-1",
        ]
    }

    static func message(
        id: String,
        role: String,
        text: String,
        atUnixMs: Int64 = nowUnixMs
    ) -> [String: Any] {
        ["id": id, "role": role, "text": text, "at": atUnixMs]
    }

    /// The committed transcript every fixture starts from; keeps the seeded
    /// conversation in a ready, non-cached state.
    static var transcript: [[String: Any]] {
        [
            message(id: "m1", role: "user", text: "Summarise the release checklist"),
            message(id: "m2", role: "assistant", text: "Three items remain: docs, coverage and the iOS gate."),
        ]
    }

    static func approval(
        id: String = "approval-1",
        toolName: String = "shell",
        reason: String = "Run the release gate before merging",
        state: String = "APPROVAL_STATE_PENDING",
        decision: String = "APPROVAL_DECISION_UNSPECIFIED",
        reviewAction: String = "Run ./repo check ios in the workspace",
        reviewTarget: String = "workspace: whalerein",
        reviewImpact: String = "Read-only check; it does not modify files.",
        reviewAvailability: String = "complete"
    ) -> [String: Any] {
        [
            "approval_id": id,
            "session_id": sessionId,
            "tool_name": toolName,
            "call_id": "call-1",
            "reason": reason,
            "digest": String(repeating: "07", count: 32),
            "version": 3,
            "expires_at_unix_ms": 9_999_999_999_999,
            "state": state,
            "decision": decision,
            "instance_id": "agent-1",
            "review_action": reviewAction,
            "review_target": reviewTarget,
            "review_impact": reviewImpact,
            "review_availability": reviewAvailability,
        ]
    }

    static func questionOption(_ label: String, description: String? = nil) -> [String: Any] {
        ["label": label, "description": description ?? NSNull()]
    }

    static func question(
        id: String,
        question: String,
        header: String? = nil,
        detail: String? = nil,
        multiSelect: Bool = false,
        options: [[String: Any]]
    ) -> [String: Any] {
        [
            "id": id,
            "question": question,
            "detail": detail ?? NSNull(),
            "header": header ?? NSNull(),
            "options": options,
            "multi_select": multiSelect,
            "intent": NSNull(),
        ]
    }

    static func questionBatch(
        id: String = "batch-1",
        phase: String = "QUESTION_OPEN",
        answerable: Bool = true,
        contentUnavailable: Bool = false,
        questions: [[String: Any]]
    ) -> [String: Any] {
        [
            "session_id": sessionId,
            "batch_id": id,
            "source_epoch": "epoch-fixture",
            "version": 1,
            "digest": String(repeating: "09", count: 32),
            "phase": phase,
            "questions": questions,
            "answerable": answerable,
            "content_unavailable": contentUnavailable,
        ]
    }

    /// A single single-select question, the common approval-style prompt.
    static func singleSelectQuestionBatch() -> [String: Any] {
        questionBatch(
            questions: [
                question(
                    id: "q1",
                    question: "Allow the Host to run the release check?",
                    header: "Confirm",
                    detail: "The command only reads the workspace.",
                    options: [
                        questionOption("Allow once"),
                        questionOption("Allow for this session", description: "Reuse the decision until the session closes"),
                        questionOption("Deny"),
                    ]
                )
            ]
        )
    }

    /// A two-question batch whose first question is multi-select, which makes
    /// the compact card show the `header · 2` count.
    static func multiSelectQuestionBatch() -> [String: Any] {
        questionBatch(
            id: "batch-multi",
            questions: [
                question(
                    id: "q1",
                    question: "Which checks should run before the release?",
                    header: "Release gates",
                    multiSelect: true,
                    options: [
                        questionOption("Unit tests", description: "Swift and Rust unit suites"),
                        questionOption("Snapshot gate", description: "Golden snapshot verify run"),
                        questionOption("Architecture gate", description: "Thin-shell architecture check"),
                    ]
                ),
                question(
                    id: "q2",
                    question: "Who signs off the release?",
                    header: "Sign-off",
                    options: [
                        questionOption("Release manager"),
                        questionOption("On-call engineer"),
                    ]
                ),
            ]
        )
    }

    static func queueItem(
        id: String,
        text: String,
        placement: String = "QUEUE_PLACEMENT_QUEUED",
        actions: [String] = ["PROMOTE", "EDIT", "REMOVE"]
    ) -> [String: Any] {
        ["id": id, "text": text, "placement": placement, "actions": actions]
    }

    static func spec(
        sessions: [[String: Any]]? = nil,
        activeSession: String = sessionId,
        conversation: [[String: Any]]? = nil,
        queue: [[String: Any]] = [],
        approval: [String: Any]? = nil,
        question: [String: Any]? = nil,
        draftText: String? = nil,
        running: Bool = false,
        sessionHistoryRevoked: Bool = false,
        hostConnectionState: String? = nil
    ) throws -> String {
        var payload: [String: Any] = [
            "host_id": hostId,
            "host_display_name": "Studio Mac",
            "sessions": sessions ?? [session()],
            "active_session": activeSession,
            "conversation": conversation ?? transcript,
            "queue": queue,
            "running": running,
            "now_unix_ms": nowUnixMs,
            "session_history_revoked": sessionHistoryRevoked,
        ]
        if let approval { payload["approval"] = approval }
        if let question { payload["question"] = question }
        if let draftText { payload["draft_text"] = draftText }
        if let hostConnectionState { payload["host_connection_state"] = hostConnectionState }
        let data = try JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys])
        guard let json = String(data: data, encoding: .utf8) else {
            throw FixtureError.encodingFailed
        }
        return json
    }

    enum FixtureError: Error {
        case encodingFailed
    }

    // MARK: - Bridges

    @MainActor
    static func idleBridge(
        draftText: String? = nil,
        approval: [String: Any]? = nil,
        question: [String: Any]? = nil,
        queue: [[String: Any]] = []
    ) throws -> AppStateBridge {
        try AppStateBridge.fixture(
            spec(queue: queue, approval: approval, question: question, draftText: draftText)
        )
    }

    /// A conversation whose history observation terminates with `revoked`, the
    /// seed path a cold launch takes when the Host rejects the device grant. The
    /// resulting conversation availability is the terminal `unavailable` state
    /// with a cached-safe recovery strip.
    @MainActor
    static func unavailableBridge() async throws -> AppStateBridge {
        let bridge = try AppStateBridge.fixture(spec(sessionHistoryRevoked: true))
        await bridge.openConversation(
            hostId: hostId,
            sessionId: sessionId,
            title: "Composer controls session"
        )
        return bridge
    }

    // MARK: - Layout helpers

    /// Standard padded surface used for chips, cards and strips.
    static func surface<V: View>(_ view: V, padding: CGFloat = 16) -> some View {
        view
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(padding)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// Full-width surface for the composer, which already owns its padding.
    static func fullWidthSurface<V: View>(_ view: V) -> some View {
        VStack(spacing: 0) {
            view
            Spacer(minLength: 0)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}
