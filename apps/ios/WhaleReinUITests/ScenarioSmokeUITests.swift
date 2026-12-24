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
            element("composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for conversation.idle-ready"
        )
    }

    func testRunningToolsScenarioLaunchesIntoActiveConversation() {
        launchScenario("conversation.running-tools")
        XCTAssertTrue(
            element("composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for conversation.running-tools"
        )
    }

    func testMultiWorkspaceScenarioOpensSessionSwitcher() {
        launchScenario("sessions.multi-workspace")
        XCTAssertTrue(
            element("sessions.create").waitForExistence(timeout: 15),
            "Expected session list create control to appear for sessions.multi-workspace"
        )
    }

    func testModelPickerScenarioLaunchesIntoConversation() {
        launchScenario("management.model-picker")
        XCTAssertTrue(
            element("composer.input").waitForExistence(timeout: 15),
            "Expected conversation composer to appear for management.model-picker"
        )
    }

    func testComposerEdgeTapsFocusInput() {
        launchScenario("conversation.idle-ready")
        let input = element("composer.input")
        XCTAssertTrue(
            input.waitForExistence(timeout: 15),
            "Expected conversation composer input to appear"
        )

        // Tap inside the leading inset edge (x ≈ 4pt, vertically centered) and
        // confirm the text view becomes first responder and accepts typed text.
        let leadingEdge = input.coordinate(withNormalizedOffset: CGVector(dx: 0.02, dy: 0.5))
        leadingEdge.tap()
        input.typeText("edge")
        let value = input.value as? String ?? ""
        XCTAssertTrue(
            value.contains("edge"),
            "Expected tapping the leading edge of composer.input to focus and accept input, got '\(value)'"
        )
    }
}
