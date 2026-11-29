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
        if let scenario = ScenarioCatalog.scenario(id: scenarioID) {
            let directory = ScenarioBuilder.temporaryDirectory()
            let service = ScenarioBuilder.service(for: scenario, directory: directory)
            NavigationStack {
                ConversationView(
                    model: ScenarioBuilder.conversationModel(for: scenario, directory: directory),
                    reasoningVisible: false,
                    management: SessionManagementModel(service: service),
                    isCached: false,
                    isCurrent: { true }
                )
            }
        }
    }
}

#Preview("Approval request") {
    if let scenario = ScenarioCatalog.scenario(id: "approvals.current") {
        let directory = ScenarioBuilder.temporaryDirectory()
        NavigationStack {
            ConversationView(
                model: ScenarioBuilder.conversationModel(for: scenario, directory: directory),
                reasoningVisible: false,
                isCached: false,
                isCurrent: { true }
            )
        }
    }
}

#Preview("Conversation") {
    if let scenario = ScenarioCatalog.scenario(id: "conversation.baseline") {
        let directory = ScenarioBuilder.temporaryDirectory()
        NavigationStack {
            ConversationView(
                model: ScenarioBuilder.conversationModel(for: scenario, directory: directory),
                reasoningVisible: false,
                isCached: false,
                isCurrent: { true }
            )
        }
    }
}

#Preview("Session management") {
    if let scenario = ScenarioCatalog.scenario(id: "sessions.compact") {
        let directory = ScenarioBuilder.temporaryDirectory()
        let service = ScenarioBuilder.service(for: scenario, directory: directory)
        let preferences = PreferencesStore(directory: directory)
        let hosts = HostListModel(service: service, preferences: preferences)
        let sessions = SessionListModel(service: service, preferences: preferences)
        SessionSwitcherView(
            models: SessionSwitcherModels(
                hosts: hosts,
                connectivity: HostConnectivityModel(),
                sessions: sessions,
                management: SessionManagementModel(service: service),
                currentConversation: SessionContext(hostId: "studio-mac", sessionId: "s-001")
            ),
            actions: SessionSwitcherActions(
                refresh: {
                    await hosts.load()
                    hosts.select("studio-mac")
                    await sessions.load(hostId: "studio-mac")
                },
                selectHost: { hostId in
                    hosts.select(hostId)
                    await sessions.load(hostId: hostId)
                },
                selectSession: { _ in },
                openConversation: { _, _ in },
                addHost: {},
                close: {}
            )
        )
    }
}
#endif
