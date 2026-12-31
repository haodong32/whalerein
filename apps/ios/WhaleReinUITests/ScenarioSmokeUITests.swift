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

    func testSessionListWorkspaceFilteringAndOpenConversation() {
        launchScenario("sessions.multi-workspace")
        let alphaPill = element("sessions.workspace./work/alpha")
        let betaPill = element("sessions.workspace./work/beta")
        let allPill = element("sessions.workspace.all")
        let rowAlpha = element("session.row.session-a")
        let rowBeta = element("session.row.session-c")

        XCTAssertTrue(alphaPill.waitForExistence(timeout: 15), "Expected alpha workspace pill")
        XCTAssertTrue(betaPill.exists, "Expected beta workspace pill")
        XCTAssertTrue(rowAlpha.waitForExistence(timeout: 5), "Expected Alpha task row")
        XCTAssertTrue(rowBeta.exists, "Expected Beta port row")

        // Filter to alpha: Beta row hides, but Beta pill must stay in the rail (no shrinking).
        alphaPill.tap()
        XCTAssertTrue(
            rowBeta.waitForNonExistence(timeout: 5),
            "Expected Beta row to be filtered out when alpha workspace is selected"
        )
        XCTAssertTrue(betaPill.exists, "Expected beta workspace pill to remain visible while filtered")
        XCTAssertTrue(rowAlpha.exists, "Expected Alpha task row to remain visible")

        // Open Alpha conversation from the chevron-free row.
        rowAlpha.tap()
        XCTAssertTrue(
            element("composer.input").waitForExistence(timeout: 10),
            "Expected tapping session row to open conversation composer"
        )

        // Navigate back to the session list and clear the workspace filter by
        // toggling the selected pill off.
        let backButton = app.navigationBars.buttons.element(boundBy: 0)
        XCTAssertTrue(backButton.waitForExistence(timeout: 5), "Expected navigation back button")
        backButton.tap()
        XCTAssertTrue(allPill.waitForExistence(timeout: 10), "Expected workspace rail after returning")
        XCTAssertTrue(betaPill.exists, "Expected beta workspace pill after returning from conversation")

        alphaPill.tap()
        XCTAssertTrue(
            rowBeta.waitForExistence(timeout: 5),
            "Expected Beta port row to return after toggling alpha workspace off"
        )

        // Open the overflow menu -> Projects sheet -> close cleanly.
        let moreMenu = element("sessions.moreMenu")
        XCTAssertTrue(moreMenu.waitForExistence(timeout: 5), "Expected overflow menu")
        moreMenu.tap()
        let projectsAction = app.descendants(matching: .any).matching(
            NSPredicate(
                format: "identifier == %@ OR label == %@ OR label == %@",
                "sessions.moreMenu.projects",
                "Projects",
                "项目"
            )
        ).firstMatch
        XCTAssertTrue(projectsAction.waitForExistence(timeout: 5), "Expected Projects item in overflow menu")
        projectsAction.tap()
        let closeProjects = element("projectsSheet.close")
        XCTAssertTrue(closeProjects.waitForExistence(timeout: 5), "Expected Projects sheet close button")
        closeProjects.tap()
        XCTAssertTrue(closeProjects.waitForNonExistence(timeout: 5), "Expected Projects sheet to dismiss")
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
