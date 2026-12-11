// Smoke UI tests backed by Rust built-in AppState scenarios.

import XCTest

final class ScenarioSmokeUITests: XCTestCase {
    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        XCUIDevice.shared.orientation = .portrait
        app = XCUIApplication()
    }

    override func tearDownWithError() throws {
        app = nil
    }

    private func launchScenario(_ id: String) {
        app.launchArguments = ["-ui-scenario", id, "-ui-reduce-motion"]
        app.launch()
    }

    private func element(_ identifier: String) -> XCUIElement {
        app.descendants(matching: .any).matching(identifier: identifier).firstMatch
    }

    func testIdleReadyScenarioLaunchesIntoConversation() {
        launchScenario("conversation.idle-ready")
        XCTAssertTrue(
            element("conversation.composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for conversation.idle-ready"
        )
    }

    func testRunningToolsScenarioLaunchesIntoActiveConversation() {
        launchScenario("conversation.running-tools")
        XCTAssertTrue(
            element("conversation.composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for conversation.running-tools"
        )
    }

    func testMultiWorkspaceScenarioOpensSessionSwitcher() {
        launchScenario("sessions.multi-workspace")
        XCTAssertTrue(
            element("switcher.search").waitForExistence(timeout: 15),
            "Expected session switcher search field to appear for sessions.multi-workspace"
        )
    }

    func testModelPickerScenarioLaunchesIntoConversation() {
        launchScenario("management.model-picker")
        XCTAssertTrue(
            element("conversation.composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for management.model-picker"
        )
    }
}
