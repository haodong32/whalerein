// Runtime UI verification for the inline-image -> lightbox path.
//
// The Debug fixture scenario materializes deterministic PNG bytes through the
// real Core ensure -> verify -> hydrate path, so this drives the production
// views (no injected local paths, no snapshot seam): gallery thumbnails decode,
// tapping opens the full-screen viewer at the right page, and the viewer closes.

import XCTest

final class AttachmentInteractionUITests: XCTestCase {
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

    private func waitUntilGone(_ element: XCUIElement, timeout: TimeInterval = 10) {
        let gone = expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: element)
        wait(for: [gone], timeout: timeout)
    }

    func testInlineGalleryMaterializesAndOpensTheViewerAtTheTappedPage() {
        launchScenario("conversation.inline-images")

        XCTAssertTrue(
            element("composer.input").waitForExistence(timeout: 25),
            "conversation did not open"
        )
        let first = element("inlineImage.att-inline-1.loaded")
        XCTAssertTrue(
            first.waitForExistence(timeout: 20),
            "the first scenario image must download, verify and hydrate into the gallery"
        )
        let second = element("inlineImage.att-inline-2.loaded")
        XCTAssertTrue(
            second.waitForExistence(timeout: 30),
            "the second gallery image must hydrate too"
        )

        second.tap()

        let lightbox = element("imageLightbox")
        XCTAssertTrue(
            lightbox.waitForExistence(timeout: 15),
            "tapping a loaded image must present the full-screen viewer"
        )
        let page = element("imageLightbox.pageIndicator")
        XCTAssertTrue(page.waitForExistence(timeout: 10))
        XCTAssertTrue(
            page.label.contains("2"),
            "the viewer must open on the tapped second page, got \(page.label)"
        )
        XCTAssertTrue(
            element("imageLightbox.metadata").waitForExistence(timeout: 10),
            "the viewer chrome must describe the image"
        )

        element("imageLightbox.close").tap()
        waitUntilGone(lightbox)
        XCTAssertTrue(
            first.exists,
            "closing the viewer must return to the conversation"
        )
    }

    func testSingleAssistantImageOpensTheViewer() {
        launchScenario("conversation.inline-images")

        let image = element("inlineImage.att-inline-3.loaded")
        XCTAssertTrue(
            image.waitForExistence(timeout: 30),
            "the assistant image must hydrate into the transcript"
        )
        image.tap()

        let lightbox = element("imageLightbox")
        XCTAssertTrue(lightbox.waitForExistence(timeout: 15))
        let page = element("imageLightbox.pageIndicator")
        XCTAssertTrue(page.waitForExistence(timeout: 10))
        XCTAssertTrue(page.label.contains("1"), "a single image viewer shows page 1")

        element("imageLightbox.close").tap()
        waitUntilGone(lightbox)
    }
}
