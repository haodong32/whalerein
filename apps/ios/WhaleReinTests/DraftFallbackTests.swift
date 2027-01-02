// Regressions for the old-route failed-send draft fallback.
//
// When the visible composer route has moved past the conversation snapshot
// the bridge still projects, `send` cannot resolve a scoped target for the
// captured session. It must persist the captured draft text for that old
// route best-effort, even when an older non-empty draft is already persisted:
// Core's revisioned `SaveDraft` is latest-wins and preserves attachment
// metadata, whereas skipping the save would drop the newer text and leave the
// older draft on disk. Normal sends (and failures on the matching route) must
// not take this fallback path.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Old-route draft fallback")
@MainActor
struct DraftFallbackTests {
    @Test("failed send on a moved route replaces an older persisted draft with the newer text")
    func fallbackReplacesOlderPersistedDraftWithNewerText() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let original = try #require(bridge.conversation?.session)
        bridge.conversationRoute = original
        try await bridge.dispatch(
            .saveDraft(session: original, text: "older persisted draft")
        )
        #expect(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId)
                == "older persisted draft"
        )

        var saved: [(session: SessionRef, text: String)] = []
        bridge.actionObserver = { action in
            if case .saveDraft(let session, let text) = action {
                saved.append((session, text))
            }
        }
        defer { bridge.actionObserver = nil }

        bridge.draftText = "newer unsent text"
        bridge.conversationRoute = SessionRef(hostId: original.hostId, sessionId: "session-other")

        await bridge.send(delivery: .send)

        #expect(bridge.draftText.isEmpty, "the old route's text must leave the composer")
        #expect(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId)
                == "newer unsent text",
            "the fallback must persist the newer text instead of keeping the older draft"
        )
        #expect(saved.count == 1, "the fallback must dispatch exactly one SaveDraft for the old route")
        #expect(saved.first?.session == original)
        #expect(saved.first?.text == "newer unsent text")
    }

    @Test("fallback updates the draft text without dropping existing draft attachments")
    func fallbackPersistsNewerTextAndKeepsDraftAttachments() async throws {
        let bridge = try AppStateBridge.scenario("picker.draft-mixed-attachments")
        let original = try #require(bridge.conversation?.session)
        let remoteRefs = try #require(bridge.conversation?.draftRemoteRefs)
        let localUploads = try #require(bridge.conversation?.draftLocalUploads)
        #expect(!remoteRefs.isEmpty && !localUploads.isEmpty, "scenario must carry both chip kinds")

        bridge.conversationRoute = original
        try await bridge.dispatch(.saveDraft(session: original, text: bridge.draftText))
        #expect(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId)
                == "/review Please check the attached logs"
        )

        let newer = "newer caption for the same attachments"
        bridge.draftText = newer
        bridge.conversationRoute = SessionRef(hostId: original.hostId, sessionId: "session-other")

        await bridge.send(delivery: .send)

        #expect(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId) == newer,
            "the recovered draft must carry the newer text"
        )
        let pushed = await bridge.waitForPushedProjection(timeout: .seconds(2)) {
            bridge.conversation?.draft == newer
        }
        #expect(pushed, "Core must project the recovered draft text")
        #expect(
            bridge.conversation?.draftRemoteRefs == remoteRefs,
            "saving plain text over the draft must keep existing remote attachment cards"
        )
        #expect(
            bridge.conversation?.draftLocalUploads == localUploads,
            "saving plain text over the draft must keep existing staged local uploads"
        )
    }

    @Test("fallback still persists the newer text when the old route had no persisted draft")
    func fallbackPersistsWhenOldRouteHadNoDraft() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let original = try #require(bridge.conversation?.session)
        #expect(try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId) == nil)

        bridge.draftText = "draft with no older copy"
        bridge.conversationRoute = SessionRef(hostId: original.hostId, sessionId: "session-other")

        await bridge.send(delivery: .send)

        #expect(bridge.draftText.isEmpty)
        #expect(
            try bridge.readDraft(hostId: original.hostId, sessionId: original.sessionId)
                == "draft with no older copy"
        )
    }

    @Test("normal sends never take the old-route fallback save path")
    func normalSendDoesNotTakeFallbackPath() async throws {
        for routeToVisibleSession in [false, true] {
            let bridge = try AppStateBridge.scenario("conversation.idle-ready")
            let original = try #require(bridge.conversation?.session)
            bridge.conversationRoute = routeToVisibleSession ? original : nil

            var saved = 0
            var sent = 0
            bridge.actionObserver = { action in
                switch action {
                case .saveDraft: saved += 1
                case .sendMessage: sent += 1
                default: break
                }
            }
            defer { bridge.actionObserver = nil }

            bridge.draftText = "ordinary send"
            await bridge.send(delivery: .send)

            #expect(bridge.draftText.isEmpty)
            #expect(bridge.conversationActionError == nil)
            #expect(sent == 1)
            #expect(saved == 0, "a matching or absent route must not dispatch the fallback SaveDraft")
        }
    }

    @Test("a failed send on the matching route surfaces the error without a fallback save")
    func failedSendOnMatchingRouteDoesNotTakeFallbackPath() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let original = try #require(bridge.conversation?.session)
        bridge.conversationRoute = original

        var saved = 0
        bridge.actionObserver = { action in
            if case .saveDraft = action { saved += 1 }
        }
        defer { bridge.actionObserver = nil }
        bridge.dispatchInterceptor = { action, _ in
            if case .sendMessage = action {
                throw FfiError.App(AppError(code: .conflict, retryable: false))
            }
            return false
        }
        defer { bridge.dispatchInterceptor = nil }

        bridge.draftText = "rejected but still current"
        await bridge.send(delivery: .send)

        #expect(saved == 0, "Core owns failed-send draft recovery on the matching route")
        #expect(bridge.conversationActionError == ErrorCode.conflict.errorKey)
    }
}
