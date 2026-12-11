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
            title: "Unpaired Invitation",
            notes: "Unpaired onboarding surface.",
            fixture: FixtureScenario(initiallyPaired: false),
            entry: .invitation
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

    static func resolve(arguments: [String]) -> Scenario {
        guard let id = argumentValue("-ui-scenario", in: arguments) else { return fallback }
        if let scenario = scenario(id: id) { return scenario }
        assertionFailure("Unknown -ui-scenario id: \(id)")
        return fallback
    }

    static func argumentValue(_ flag: String, in arguments: [String]) -> String? {
        guard let index = arguments.firstIndex(of: flag), index + 1 < arguments.count else {
            return nil
        }
        return arguments[index + 1]
    }
}

#endif
