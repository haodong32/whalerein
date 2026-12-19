// Regressions for session navigation when the active switcher filters hide
// the target: fork children, deep links, bootstrap and the open title.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Hidden session navigation")
@MainActor
struct HiddenSessionNavigationTests {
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

    private func conversationView(
        bridge: AppStateBridge,
        hostId: String,
        sessionId: String,
        title: String
    ) -> ConversationView {
        ConversationView(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            sessionTitle: title,
            reasoningVisible: false,
            defaultRunningDelivery: .queue,
            isCached: false
        )
    }

    @Test("fork opens the confirmed child when an active search hides its row")
    func forkOpensChildHiddenBySearchFilter() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        await bridge.openConversation(hostId: hostId, sessionId: "session-c", title: "Beta port")
        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        bridge.refresh(.sessionList)
        #expect(!bridge.sessionRows.contains { $0.sessionId == "session-c" })

        let view = RootView(runtime: runtime)
        await view.runFork(hostId: hostId, sessionId: "session-c")

        #expect(
            runtime.conversation?.sessionId == "session-c-fork",
            "a confirmed fork must open its child by identity even when the filtered list hides its row"
        )
        let opened = await waitUntil {
            bridge.openSessionId == "session-c-fork"
                && bridge.conversation?.session?.sessionId == "session-c-fork"
        }
        #expect(opened)
        #expect(!bridge.sessionRows.contains { $0.sessionId == "session-c-fork" })
    }

    @Test("bootstrap opens a pending deep-link target hidden by an active search")
    func bootstrapOpensDeepLinkTargetHiddenBySearch() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        bridge.refresh(.sessionList)
        runtime.pendingDeepLink = .openSession(hostId: hostId, sessionId: "session-c")

        await runtime.bootstrapConversation()

        #expect(runtime.pendingDeepLink == nil)
        #expect(
            runtime.conversation?.sessionId == "session-c",
            "bootstrap must open a pending target by identity even when the search hides its row"
        )
        #expect(!bridge.sessionRows.contains { $0.sessionId == "session-c" })
        let opened = await waitUntil { bridge.openSessionId == "session-c" }
        #expect(opened)
        #expect(bridge.conversation?.session?.sessionId == "session-c")
    }

    @Test("bootstrap opens an archived deep-link target hidden by the archive filter")
    func bootstrapOpensArchivedDeepLinkTarget() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        runtime.pendingDeepLink = .openSession(hostId: hostId, sessionId: "session-archived")
        await runtime.bootstrapConversation()

        #expect(runtime.pendingDeepLink == nil)
        #expect(runtime.conversation?.sessionId == "session-archived")
        #expect(!bridge.sessionRows.contains { $0.sessionId == "session-archived" })
        let opened = await waitUntil { bridge.openSessionId == "session-archived" }
        #expect(opened)
        bridge.refresh(.shell)
        #expect(bridge.shell?.lastSession?.title == "Old experiment")
    }

    @Test("handleDeepLink opens a target hidden by the active search and clears the pending link")
    func handleDeepLinkOpensTargetHiddenBySearch() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)

        await runtime.launchRestore()
        #expect(runtime.conversation?.sessionId == "session-a")
        let hostId = try #require(runtime.selectedHostId)
        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        bridge.refresh(.sessionList)
        #expect(!bridge.sessionRows.contains { $0.sessionId == "session-c" })

        runtime.handleDeepLink(.openSession(hostId: hostId, sessionId: "session-c"))

        let delivered = await waitUntil {
            runtime.pendingDeepLink == nil && runtime.conversation?.sessionId == "session-c"
        }
        #expect(delivered, "a hidden deep-link target must still open and clear the pending link")
        #expect(runtime.pendingDeepLink == nil)
        #expect(runtime.conversation?.sessionId == "session-c")
        let opened = await waitUntil { bridge.openSessionId == "session-c" }
        #expect(opened)
    }

    @Test("a hidden opened session shows Core's resolved title instead of a stale shell title")
    func hiddenOpenedSessionUsesCoreResolvedTitle() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        await bridge.loadSessions(hostId: hostId)
        try await bridge.dispatch(.searchSessions(query: "Alpha"))
        bridge.refresh(.sessionList)
        await bridge.openConversation(
            hostId: hostId,
            sessionId: "session-c",
            title: "Stale shell title"
        )
        bridge.refresh(.shell)
        #expect(bridge.shell?.lastSession?.title == "Beta port")

        let view = conversationView(
            bridge: bridge,
            hostId: hostId,
            sessionId: "session-c",
            title: "Stale shell title"
        )
        #expect(view.resolvedTitle == "Beta port")
    }

    @Test("hiding the open session refreshes its title from Core details")
    func hiddenOpenedSessionRefreshesDetailTitle() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        await bridge.loadSessions(hostId: hostId)
        let createdId = try #require(
            await bridge.createSession(
                hostId: hostId,
                request: SessionCreateRequest(
                    cwd: "/work/beta",
                    workspaceId: nil,
                    agentPreset: nil,
                    preferredSessionId: nil,
                    instanceId: nil
                )
            )
        )
        bridge.refresh(.sessionList)
        #expect(bridge.sessionRows.contains { $0.sessionId == createdId })

        await bridge.openConversation(hostId: hostId, sessionId: createdId, title: "")
        bridge.refresh(.shell)
        #expect(bridge.shell?.lastSession?.title == createdId)

        await bridge.setSessionWorkspaceFilter("/work/alpha")
        #expect(!bridge.sessionRows.contains { $0.sessionId == createdId })

        let refreshed = await waitUntil {
            bridge.inspection(for: hostId, sessionId: createdId)?.details?.sessionId == createdId
                && bridge.inspection(for: hostId, sessionId: createdId)?.details?.title == "New session"
        }
        #expect(refreshed, "the hidden open session must refresh its Core title")
        let view = conversationView(
            bridge: bridge,
            hostId: hostId,
            sessionId: createdId,
            title: ""
        )
        #expect(view.resolvedTitle == "New session")
    }
}
