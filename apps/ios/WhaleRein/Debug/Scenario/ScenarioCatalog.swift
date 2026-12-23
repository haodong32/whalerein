// Debug scenario catalog backed directly by Rust Core's deterministic
// `MobileAppController.scenario(scenarioId:)` backend.

import Foundation

#if DEBUG

enum ScenarioCatalog {
    static let fallback = Scenario.normal

    static let all: [Scenario] = [
        Scenario(
            id: "conversation.idle-ready",
            category: .conversation,
            title: "Conversation (Idle Ready)",
            notes: "Paired Core scenario with committed transcript, pending approval, and pending question.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "conversation.running-tools",
            category: .conversation,
            title: "Conversation (Running Tools)",
            notes: "Active turn with streaming tools and steer/queue delivery choices.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "sessions.multi-workspace",
            category: .sessionManagement,
            title: "Session Switcher (Multi-Workspace)",
            notes: "Multiple workspace groups projected by Core.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .sessionSwitcher
        ),
        Scenario(
            id: "management.model-picker",
            category: .sessionManagement,
            title: "Model Picker",
            notes: "Model catalog and effort selection projected by Core.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "onboarding.unpaired",
            category: .onboarding,
            title: "Unpaired Standalone Pairing",
            notes: "Unpaired onboarding surface: the scan-first pairing root.",
            fixture: FixtureScenario(initiallyPaired: false),
            entry: .standalonePairing
        ),
        Scenario(
            id: "settings.baseline",
            category: .settings,
            title: "Settings",
            notes: "Settings sheet over the paired Core scenario.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .settings
        ),
        Scenario(
            id: "diagnostics.baseline",
            category: .diagnostics,
            title: "Diagnostics",
            notes: "Diagnostics sheet over the paired Core scenario.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .diagnostics
        ),
    ]

    static func scenario(id: String) -> Scenario? {
        all.first { $0.id == id }
    }

    static func grouped() -> [(category: Scenario.Category, scenarios: [Scenario])] {
        Scenario.Category.allCases.compactMap { category in
            let scenarios = all.filter { $0.category == category }
            guard !scenarios.isEmpty else { return nil }
            return (category, scenarios)
        }
    }

}

#endif
