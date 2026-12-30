// Debuggable app scenario definition. Business behavior lives in Rust Core's
// scenario backend (`MobileAppController.scenario`); this value only selects
// the Rust scenario id, initial entry surface, and presentation overrides.

import Foundation

enum ScenarioEntry: String, Equatable, Sendable, CaseIterable {
    case conversation
    case standalonePairing
    case cloudSignIn
    case serviceSelection
    case settings
    case diagnostics
    case sessionSwitcher

    var title: String {
        switch self {
        case .conversation: "Conversation"
        case .standalonePairing: "Standalone pairing"
        case .cloudSignIn: "Cloud sign-in"
        case .serviceSelection: "Service selection"
        case .settings: "Settings"
        case .diagnostics: "Diagnostics"
        case .sessionSwitcher: "Session switcher"
        }
    }
}

struct FixtureScenario: Equatable, Sendable {
    var initiallyPaired = false
}

struct Scenario: Identifiable, Equatable, Sendable {
    enum Category: String, Equatable, Sendable, CaseIterable {
        case onboarding
        case conversation
        case activity
        case sessionManagement = "session-management"
        case settings
        case diagnostics

        var title: String {
            switch self {
            case .onboarding: "Onboarding"
            case .conversation: "Conversation"
            case .activity: "Activity projection"
            case .sessionManagement: "Session management"
            case .settings: "Settings"
            case .diagnostics: "Diagnostics"
            }
        }
    }

    /// Debug UI fixture id whose attachment downloads materialize real PNGs.
    static let uiInlineImagesID = "conversation.inline-images"

    let id: String
    let category: Category
    let title: String
    let notes: String
    let fixture: FixtureScenario
    let entry: ScenarioEntry

    init(
        id: String,
        category: Category,
        title: String,
        notes: String,
        fixture: FixtureScenario = FixtureScenario(),
        entry: ScenarioEntry = .conversation
    ) {
        self.id = id
        self.category = category
        self.title = title
        self.notes = notes
        self.fixture = fixture
        self.entry = entry
    }

    static let normal = Scenario(
        id: "normal",
        category: .onboarding,
        title: "Normal launch",
        notes: "Real Core through the binding with existing on-device state.",
        entry: .conversation
    )
}
