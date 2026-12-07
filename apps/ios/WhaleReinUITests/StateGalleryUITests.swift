// Verifies the Debug state gallery: it lists the one scenario catalog, applies
// a scenario by rebuilding the runtime, and leaves no separate state source.

import XCTest
import UIKit

final class StateGalleryUITests: WhaleReinUITestCase {
    func testDeveloperOverlayCanMoveWithoutBlockingNavigation() {
        launchAndOpenConversation(scenario: "conversation.fixture-local")
        let badge = waitFor("developer.fixture")
        let original = badge.frame
        let start = badge.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        let end = start.withOffset(CGVector(dx: -80, dy: -100))
        start.press(forDuration: 0.1, thenDragTo: end)
        XCTAssertLessThan(badge.frame.minX, original.minX - 30)
        XCTAssertLessThan(badge.frame.minY, original.minY - 30)
        tap(waitFor("conversation.settings"))
        XCTAssertTrue(scrollTo("settings.developer").exists)
    }

    func testPreviewCanHideAndRestoreDeveloperStatusBars() {
        launchAndOpenConversation(scenario: "conversation.fixture-local")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.developer"))
        let toggle = waitFor("developer.hideStatusBars")
        toggle.coordinate(withNormalizedOffset: CGVector(dx: 0.9, dy: 0.5)).tap()
        let enabled = XCTNSPredicateExpectation(predicate: NSPredicate(format: "value == '1'"), object: toggle)
        XCTAssertEqual(XCTWaiter.wait(for: [enabled], timeout: 10), .completed)
        tap(app.navigationBars["Developer Tools"].buttons["Done"])
        XCTAssertTrue(app.navigationBars["Developer Tools"].waitForNonExistence(timeout: 10))
        XCTAssertTrue(waitFor("conversation.settings").exists)
        XCTAssertTrue(element("developer.fixture").waitForNonExistence(timeout: 10))
        XCTAssertFalse(element("developer.local").exists)

        tap(waitFor("conversation.settings"))
        XCTAssertFalse(element("developer.fixture.sheet").exists)
        tap(scrollTo("settings.developer"))
        tap(waitFor("developer.gallery"))
        XCTAssertFalse(element("developer.fixture.sheet").exists)
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 10))
        tap(search)
        search.typeText("onboarding.unpaired")
        tap(waitFor("gallery.scenario.onboarding.unpaired"))
        XCTAssertTrue(waitFor("invitation.field", timeout: 20).exists)
        XCTAssertFalse(element("developer.fixture").exists)
        tap(waitFor("developer.open"))
        let restoreToggle = waitFor("developer.hideStatusBars")
        restoreToggle.coordinate(withNormalizedOffset: CGVector(dx: 0.9, dy: 0.5)).tap()
        tap(app.navigationBars["Developer Tools"].buttons["Done"])
        XCTAssertTrue(waitFor("developer.fixture").exists)
    }

    func testWideLayoutDeveloperToolsAndGallery() throws {
        guard UIDevice.current.userInterfaceIdiom == .pad else {
            throw XCTSkip("The wide-layout acceptance case requires an iPad simulator.")
        }
        launchAndOpenConversation(scenario: "conversation.fixture-local")
        XCTAssertTrue(waitFor("session.sidebar").exists)
        XCTAssertEqual(waitFor("developer.local").label, "Local")
        XCTAssertEqual(waitFor("developer.fixture").label, "Fixture data")
        tap(waitFor("conversation.settings"))
        XCTAssertTrue(waitFor("environment.local.sheet").exists)
        tap(scrollTo("settings.developer"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 10))
        tap(search)
        search.typeText("onboarding.unpaired")
        tap(waitFor("gallery.scenario.onboarding.unpaired"))
        XCTAssertTrue(waitFor("invitation.field", timeout: 20).exists)
        XCTAssertTrue(waitFor("developer.fixture").exists)
    }

    func testGalleryFailureKeepsTheCurrentFixture() {
        launchScenario("onboarding.unpaired")
        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        tap(waitFor("gallery.scenario.onboarding.fixture-storage-unavailable"))
        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 20))
        tap(alert.buttons["Done"])
        XCTAssertTrue(waitFor("developer.fixture").exists)
        XCTAssertTrue(waitFor("invitation.field").exists)
    }

    private func selectSettingsScenario() {
        let search = app.searchFields.firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 10))
        tap(search)
        search.typeText("settings.baseline")
        // Filtering is asynchronous, and the matched row can land below the
        // fold; wait for it, then reveal it before tapping.
        XCTAssertTrue(waitFor("gallery.scenario.settings.baseline", timeout: 10).exists)
        tap(scrollTo("gallery.scenario.settings.baseline"))
    }

    func testFixtureResetOpensAFreshScenario() {
        launchAndOpenConversation(scenario: "onboarding.paired")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.developer"))
        tap(scrollTo("developer.resetFixture"))
        tap(waitFor("developer.resetFixture.confirm"))
        XCTAssertTrue(waitForDisappearance("developer.resetFixture.confirm", timeout: 20))
        // The rebuilt runtime shields the screen while it restores; the debug
        // chip only returns after the shield clears.
        XCTAssertTrue(waitForDisappearance("privacy.shield", timeout: 20))
        waitFor("conversation.settings", timeout: 20)
        waitFor("developer.fixture")
    }

    func testStagingCanBeSelectedBeforeSignIn() {
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        tap(waitFor("developer.open", timeout: 30))
        let active = waitFor("service.active")
        if !active.label.contains("Staging") {
            tap(waitFor("service.option.cloud-staging"))
            tap(waitFor("service.confirm"))
        }
        let staging = NSPredicate(format: "label CONTAINS %@", "Staging")
        let selected = XCTNSPredicateExpectation(predicate: staging, object: active)
        XCTAssertEqual(XCTWaiter.wait(for: [selected], timeout: 30), .completed)
    }

    func testLiveStagingAndFixtureMarkersFollowTheirOwnContexts() {
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        tap(waitFor("developer.open", timeout: 30))
        tap(waitFor("service.option.cloud-staging"))
        tap(waitFor("service.confirm"))
        let staging = NSPredicate(format: "label CONTAINS %@", "Staging")
        XCTAssertEqual(XCTWaiter.wait(for: [XCTNSPredicateExpectation(predicate: staging, object: waitFor("service.active"))], timeout: 30), .completed)
        tap(app.buttons["Done"])
        XCTAssertTrue(waitFor("developer.staging").exists)
        XCTAssertFalse(element("developer.fixture").exists)
        XCTAssertFalse(element("developer.stagingBuild").exists)
        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        tap(waitFor("gallery.scenario.onboarding.unpaired"))
        XCTAssertTrue(waitFor("developer.fixture", timeout: 20).exists)
        XCTAssertFalse(element("developer.staging").exists)
        tap(waitFor("developer.exitFixture"))
        XCTAssertTrue(waitFor("developer.staging", timeout: 30).exists)
        XCTAssertFalse(element("developer.fixture").exists)
    }

    func testStagingBuildAndFixtureLabelsAreDistinctInChinese() {
        launchAndOpenConversation(
            scenario: "conversation.staging",
            extraArguments: ["-AppleLanguages", "(zh-Hans)", "-AppleLocale", "zh_CN"]
        )
        XCTAssertEqual(waitFor("developer.stagingBuild").label, "Staging 构建")
        XCTAssertEqual(waitFor("developer.fixture").label, "示例数据")
        XCTAssertFalse(element("developer.staging").exists)
    }

    func testFixtureEnvironmentMarkersRemainDistinct() {
        let cases: [(scenario: String, marker: String, sheet: String, language: String, fixture: String)] = [
            ("conversation.fixture-staging", "developer.staging", "environment.staging.sheet", "en", "Fixture data"),
            ("conversation.fixture-local", "developer.local", "environment.local.sheet", "zh-Hans", "示例数据")
        ]
        for item in cases {
            launchAndOpenConversation(
                scenario: item.scenario,
                extraArguments: ["-AppleLanguages", "(\(item.language))", "-AppleLocale", item.language]
            )
            XCTAssertTrue(waitFor(item.marker).exists)
            XCTAssertEqual(waitFor("developer.fixture").label, item.fixture)
            XCTAssertFalse(element("developer.stagingBuild").exists)
            tap(waitFor("conversation.settings"))
            XCTAssertTrue(waitFor(item.sheet).exists)
            XCTAssertEqual(waitFor("developer.fixture.sheet").label, item.fixture)
        }
    }

    func testFixtureServiceShortcutWaitsForSettingsToClose() {
        launchAndOpenConversation(scenario: "onboarding.paired")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("developer.fixture.switchEnvironment"))
        XCTAssertTrue(waitFor("service.option.cloud-staging", timeout: 30).exists)
    }

    func testBootstrapGalleryOpensSettingsAfterDeveloperSheetCloses() {
        launchScenario("onboarding.slow-start")
        tap(waitFor("developer.bootstrap"))
        tap(waitFor("developer.bootstrap.gallery"))
        selectSettingsScenario()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 20))
        XCTAssertTrue(waitFor("developer.fixture.sheet").exists)
    }

    func testSwitchingEnvironmentFromFixtureReopensDeveloperTools() {
        launchAndOpenConversation(scenario: "onboarding.paired")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.developer"))
        tap(waitFor("developer.tools.switchEnvironment"))
        XCTAssertTrue(waitFor("service.option.cloud-staging", timeout: 30).exists)
        XCTAssertFalse(element("developer.fixture.sheet").exists)
    }

    func testGalleryCanOpenASettingsScenario() {
        launchScenario("onboarding.unpaired")
        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        selectSettingsScenario()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 20))
        XCTAssertTrue(waitFor("developer.fixture.sheet").exists)
    }

    func testFixtureRequiresReturningToLiveBeforeSwitchingEnvironments() {
        launchScenario("onboarding.unpaired")
        XCTAssertTrue(waitFor("developer.fixture.switchEnvironment").exists)
        XCTAssertFalse(element("service.option.cloud-staging").exists)
    }

    func testFixtureStartupFailureKeepsDeveloperToolsAvailable() {
        launchScenario("onboarding.fixture-storage-unavailable")
        let alert = app.alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 30))
        XCTAssertTrue(alert.staticTexts["Could not open the fixture. Try again."].exists)
        tap(alert.buttons["Done"])
        tap(waitFor("developer.bootstrap.continue"))
        XCTAssertTrue(waitFor("developer.open", timeout: 30).exists)
        XCTAssertFalse(element("developer.fixture").exists)
    }

    func testDeveloperToolsRemainAvailableWhenConfigurationFails() {
        launchScenario("onboarding.configuration-unavailable")
        XCTAssertTrue(waitFor("service.configurationError").exists)
        tap(waitFor("service.configurationRetry"))
        XCTAssertTrue(waitFor("service.configurationError").exists)
        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)
    }

    func testDeveloperEnvironmentsAreAvailableBeforeSignIn() {
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        tap(waitFor("developer.open", timeout: 30))
        XCTAssertTrue(scrollTo("service.option.cloud-staging").exists)
        XCTAssertTrue(scrollTo("service.option.cloud-local").exists)
    }

    func testGalleryIsLocalizedInSimplifiedChinese() {
        launchScenario("onboarding.unpaired", extraArguments: ["-AppleLanguages", "(zh-Hans)", "-AppleLocale", "zh_CN"])
        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(app.staticTexts["登录与配对"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["未配对邀请"].exists)
    }

    func testFixtureExitRestoresLiveOnboarding() {
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        tap(waitFor("developer.open", timeout: 30))
        tap(waitFor("developer.gallery"))
        tap(waitFor("gallery.scenario.onboarding.paired"))
        waitFor("conversation.settings", timeout: 20)
        tap(waitFor("developer.exitFixture"))
        waitFor("developer.open", timeout: 30)
        XCTAssertTrue(element("developer.fixture").waitForNonExistence(timeout: 10))
    }

    func testColdLaunchAfterFixtureTerminationReturnsToLiveContext() {
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        tap(waitFor("developer.open", timeout: 30))
        tap(waitFor("developer.gallery"))
        tap(waitFor("gallery.scenario.onboarding.paired"))
        XCTAssertTrue(waitFor("developer.fixture", timeout: 20).exists)
        app.terminate()
        app.launch()
        XCTAssertTrue(waitFor("developer.open", timeout: 30).exists)
        XCTAssertFalse(element("developer.fixture").exists)
    }

    func testColdLaunchAfterInterruptedFixtureStartupReturnsToLiveContext() {
        launchScenario("onboarding.slow-start")
        XCTAssertTrue(waitFor("developer.bootstrap").exists)
        app.terminate()
        app.launchArguments = ["-AppleLanguages", "(en)", "-AppleLocale", "en_US"]
        app.launch()
        XCTAssertTrue(waitFor("developer.open", timeout: 30).exists)
        XCTAssertFalse(element("developer.fixture").exists)
    }

    func testDeveloperMarkersRemainAccessibleInDarkLargeText() {
        launchAndOpenConversation(
            scenario: "conversation.large-text", extraArguments: ["-AppleInterfaceStyle", "Dark"]
        )
        XCTAssertEqual(waitFor("developer.fixture").label, "Fixture data")
        XCTAssertEqual(waitFor("developer.exitFixture").label, "Exit fixture")
        tap(waitFor("conversation.settings"))
        XCTAssertEqual(waitFor("developer.fixture.sheet").label, "Fixture data")
        let developer = scrollTo("settings.developer")
        XCTAssertTrue(developer.label.contains("Developer"))
        XCTAssertTrue(developer.label.contains("DEBUG"))
    }

    func testDeveloperToolsAccessibilityAudit() throws {
        launchAndOpenConversation(scenario: "conversation.fixture-local")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.developer"))
        XCTAssertTrue(waitFor("developer.gallery").exists)
        try app.performAccessibilityAudit(for: [.sufficientElementDescription, .hitRegion, .textClipped])
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)
        try app.performAccessibilityAudit(for: [.sufficientElementDescription, .hitRegion, .textClipped])
    }

    func testVoiceOverReadsCurrentScenarioAndGalleryItems() throws {
        #if targetEnvironment(simulator)
        throw XCTSkip("VoiceOver navigation requires a physical iOS device; Simulator does not support it.")
        #else
        guard #available(iOS 27.0, *) else {
            throw XCTSkip("VoiceOver automation requires iOS 27 or later.")
        }
        launchAndOpenConversation(scenario: "conversation.fixture-local")
        tap(waitFor("conversation.settings"))
        tap(scrollTo("settings.developer"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)

        let voiceOver = XCUIDevice.shared.voiceOverService
        let wasEnabled = voiceOver.isEnabled
        if !wasEnabled { try voiceOver.enable() }
        defer { if !wasEnabled { try? voiceOver.disable() } }
        XCTAssertTrue(voiceOver.isEnabled)
        var heardCurrent = false
        var heardScenario = false
        var heardGalleryItem = false
        for _ in 0..<40 {
            let speech = try voiceOver.moveForward().utterance
            heardCurrent = heardCurrent || speech.localizedCaseInsensitiveContains("Current scenario")
            heardScenario = heardScenario || speech.localizedCaseInsensitiveContains("Local fixture conversation")
            heardGalleryItem = heardGalleryItem || speech.localizedCaseInsensitiveContains("Unpaired invitation")
            if heardCurrent && heardScenario && heardGalleryItem { break }
        }
        XCTAssertTrue(heardCurrent, "VoiceOver must announce the current scenario label")
        XCTAssertTrue(heardScenario, "VoiceOver must announce the current scenario name")
        XCTAssertTrue(heardGalleryItem, "VoiceOver must announce a selectable scenario")
        #endif
    }

    func testDeveloperToolsAreAvailableFromSettings() {
        launchAndOpenConversation(scenario: "onboarding.paired")
        tap(waitFor("conversation.settings"))
        XCTAssertTrue(waitFor("developer.fixture.sheet").exists)
        tap(scrollTo("settings.developer"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)
    }

    func testDeveloperToolsAreAvailableDuringBootstrap() {
        launchScenario("onboarding.slow-start")
        tap(waitFor("developer.bootstrap"))
        tap(waitFor("developer.bootstrap.continue"))
        tap(waitFor("developer.bootstrap.gallery"))
        tap(waitFor("gallery.scenario.onboarding.paired"))
        XCTAssertTrue(waitFor("conversation.settings", timeout: 20).exists)
        XCTAssertTrue(waitFor("developer.exitFixture").exists)
    }

    func testGalleryListsCatalogAndAppliesScenario() {
        app.launchArguments = [
            "-ui-scenario", "onboarding.unpaired",
            "-AppleLanguages", "(en)", "-AppleLocale", "en_US"
        ]
        app.launch()

        tap(waitFor("developer.open"))
        tap(waitFor("developer.gallery"))
        XCTAssertTrue(waitFor("gallery.current").exists)

        let target = element("gallery.scenario.conversation.streaming")
        for _ in 0..<8 {
            if target.exists, target.isHittable, target.frame.maxY < app.frame.maxY - 80 { break }
            app.swipeUp()
        }
        XCTAssertTrue(target.waitForExistence(timeout: 5), "gallery must list conversation.streaming")
        target.tap()

        // The rebuilt runtime opens the conversation again and the gallery is
        // gone; the applied scenario is the new environment.
        XCTAssertTrue(waitFor("conversation.settings").waitForExistence(timeout: 10))
        XCTAssertTrue(waitFor("developer.exitFixture").exists)
        XCTAssertFalse(element("gallery.current").exists)
    }
}
