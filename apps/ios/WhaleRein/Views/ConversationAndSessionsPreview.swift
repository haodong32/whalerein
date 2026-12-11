import SwiftUI
#if DEBUG
#Preview("Composer layout") {
    ConversationFixturePreview(scenarioID: "conversation.baseline")
}

#Preview("Composer layout · Dark") {
    ConversationFixturePreview(scenarioID: "conversation.baseline")
        .preferredColorScheme(.dark)
}

private struct ConversationFixturePreview: View {
    let scenarioID: String

    var body: some View {
        if let bridge = try? AppStateBridge.scenario("conversation.idle-ready") {
            NavigationStack {
                ConversationView(
                    bridge: bridge,
                    hostId: "studio-mac",
                    sessionId: "s-001",
                    sessionTitle: "Release checklist",
                    reasoningVisible: false,
                    isCached: false,
                    isCurrent: { true }
                )
            }
        }
    }
}

#Preview("Approval request") {
    ConversationFixturePreview(scenarioID: "approvals.current")
}

#Preview("Conversation") {
    ConversationFixturePreview(scenarioID: "conversation.baseline")
}

#Preview("Session management") {
    let appState = try? AppStateBridge.scenario("sessions.multi-workspace")
    SessionSwitcherView(
        models: SessionSwitcherModels(
            appState: appState,
            currentConversation: SessionContext(hostId: "studio-mac", sessionId: "s-001")
        ),
        actions: SessionSwitcherActions(
            refresh: {
                await appState?.loadHosts()
                appState?.selectHost("studio-mac")
                await appState?.loadSessions(hostId: "studio-mac")
            },
            selectHost: { hostId in
                appState?.selectHost(hostId)
                await appState?.loadSessions(hostId: hostId)
            },
            selectSession: { _ in },
            openConversation: { _, _ in },
            close: {}
        )
    )
}
#endif
