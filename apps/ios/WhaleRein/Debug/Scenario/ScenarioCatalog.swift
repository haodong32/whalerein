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
            id: Scenario.uiInlineImagesID,
            category: .conversation,
            title: "Conversation (Inline Images)",
            notes: "Committed history with an inline gallery and a folded tool attachment; downloads materialize a PNG.",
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
            id: "activity.running",
            category: .activity,
            title: "Activity (Running)",
            notes: "Core activity projection: running turn, no pending input.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "activity.awaiting-approval",
            category: .activity,
            title: "Activity (Awaiting Approval)",
            notes: "Core activity projection: pending tool approval.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "activity.awaiting-question",
            category: .activity,
            title: "Activity (Awaiting Question)",
            notes: "Core activity projection: pending question batch.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "activity.completed",
            category: .activity,
            title: "Activity (Completed)",
            notes: "Core activity projection: last turn completed.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "activity.failed",
            category: .activity,
            title: "Activity (Failed)",
            notes: "Core activity projection: last turn failed.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
        ),
        Scenario(
            id: "activity.multi-session",
            category: .activity,
            title: "Activity (Multi-Session)",
            notes: "Core activity projection focused on one of two running sessions.",
            fixture: FixtureScenario(initiallyPaired: true),
            entry: .conversation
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
