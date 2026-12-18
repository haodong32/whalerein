#if ENABLE_DEV_TOOLS
import Foundation

enum DeveloperText {
    static var section: String { String(localized: "developer.section", table: "Developer") }
    static var title: String { String(localized: "developer.title", table: "Developer") }
    static var fixture: String { String(localized: "developer.fixture", table: "Developer") }
    static var hideStatusBars: String { String(localized: "developer.hideStatusBars", table: "Developer") }
    static var hideStatusBarsHelp: String { String(localized: "developer.hideStatusBarsHelp", table: "Developer") }
    static var exitFixture: String { String(localized: "developer.exitFixture", table: "Developer") }
    static var environment: String { String(localized: "developer.environment", table: "Developer") }
    static var configurationUnavailable: String { String(localized: "developer.configurationUnavailable", table: "Developer") }
    static var information: String { String(localized: "developer.information", table: "Developer") }
    static var fixtureError: String { String(localized: "developer.fixtureError", table: "Developer") }
    static var switchEnvironment: String { String(localized: "developer.switchEnvironment", table: "Developer") }
    static var fixtureData: String { String(localized: "developer.fixtureData", table: "Developer") }
    static var resetFixture: String { String(localized: "developer.resetFixture", table: "Developer") }
    static var resetFixtureConfirm: String { String(localized: "developer.resetFixtureConfirm", table: "Developer") }
    static var build: String { String(localized: "developer.build", table: "Developer") }
    static var buildNumber: String { String(localized: "developer.buildNumber", table: "Developer") }
    static var version: String { String(localized: "developer.version", table: "Developer") }
    static var channel: String { String(localized: "developer.channel", table: "Developer") }
    static var commit: String { String(localized: "developer.commit", table: "Developer") }
    static var branch: String { String(localized: "developer.branch", table: "Developer") }
    static var buildTime: String { String(localized: "developer.buildTime", table: "Developer") }
    static var currentScenario: String { String(localized: "developer.currentScenario", table: "Developer") }
    static var liveScenario: String { String(localized: "developer.liveScenario", table: "Developer") }
    static var galleryTitle: String { String(localized: "developer.galleryTitle", table: "Developer") }
    static var searchScenarios: String { String(localized: "developer.searchScenarios", table: "Developer") }
    static var opensScenario: String { String(localized: "developer.opensScenario", table: "Developer") }
    static var stagingBuild: String { String(localized: "developer.stagingBuild", table: "Developer") }
    static var continueApp: String { String(localized: "developer.continueApp", table: "Developer") }
    static var retryStartup: String { String(localized: "developer.retryStartup", table: "Developer") }
    static var startupLoading: String { String(localized: "developer.startupLoading", table: "Developer") }

    /// Channel-aware build label (`DEV` / `PREVIEW` / `PROD`), with the
    /// staging marker appended only when the launch points at Staging.
    static func buildLabel(staging: Bool) -> String {
        let label = BuildInfo.current.displayLabel
        return staging ? "\(label) · \(stagingBuild)" : label
    }

    static func scenarioTitle(_ scenario: Scenario) -> String {
        Bundle.main.localizedString(forKey: "scenario.\(scenario.id).title", value: scenario.title, table: "Developer")
    }

    static func scenarioNotes(_ scenario: Scenario) -> String {
        Bundle.main.localizedString(forKey: "scenario.\(scenario.id).notes", value: scenario.notes, table: "Developer")
    }

    static func category(_ category: Scenario.Category) -> String {
        Bundle.main.localizedString(forKey: "scenario.category.\(category.rawValue)", value: category.title, table: "Developer")
    }

    static func entry(_ entry: ScenarioEntry) -> String {
        Bundle.main.localizedString(forKey: "scenario.entry.\(entry.rawValue)", value: entry.title, table: "Developer")
    }
}
#endif
