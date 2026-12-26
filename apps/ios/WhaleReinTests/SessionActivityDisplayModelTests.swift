// VoiceOver label for the Live Activity / Dynamic Island surfaces.
//
// The label is assembled from the same resolved values every form factor
// renders, so a privacy-hidden card must name the phase once instead of
// announcing the visible phase label twice.

import Foundation
import XCTest
@testable import WhaleRein

final class SessionActivityDisplayModelTests: XCTestCase {
    private func model(
        phase: SessionActivityPhaseValue = .awaitingApproval,
        phaseLabel: String = "Needs approval",
        title: String = "Fix flaky checkout tests",
        hostLabel: String = "Studio Mac",
        pendingLabel: String? = "2 pending",
        staleLabel: String? = nil,
        hidesTitleOnLockScreen: Bool = false
    ) -> SessionActivityDisplayModel {
        SessionActivityDisplayModel(
            phase: phase,
            title: title,
            hostLabel: hostLabel,
            workspaceLabel: "whalerein",
            agentLabel: "Builder",
            phaseLabel: phaseLabel,
            pendingLabel: pendingLabel,
            startedAt: Date(timeIntervalSince1970: 0),
            hidesTitleOnLockScreen: hidesTitleOnLockScreen,
            staticElapsedText: "02:18",
            staleLabel: staleLabel
        )
    }

    func testLabelNamesTitlePhaseHostAndPendingCount() {
        XCTAssertEqual(
            model().accessibilityLabel,
            "Fix flaky checkout tests, Needs approval, Studio Mac, 2 pending"
        )
    }

    func testPrivacyModeNamesThePhaseOnceAndKeepsTheTitleOut() {
        let label = model(hidesTitleOnLockScreen: true).accessibilityLabel
        XCTAssertEqual(label, "Needs approval, Studio Mac, 2 pending")
        XCTAssertFalse(
            label.contains("Needs approval, Needs approval"),
            "the visible phase label is the title in privacy mode; announcing it twice is redundant"
        )
        XCTAssertFalse(label.contains("Fix flaky checkout tests"))
    }

    func testStaleHintIsAppendedOnce() {
        let label = model(
            phase: .running,
            phaseLabel: "Running",
            pendingLabel: nil,
            staleLabel: "Tap to refresh"
        ).accessibilityLabel
        XCTAssertEqual(
            label,
            "Fix flaky checkout tests, Running, Studio Mac, Tap to refresh"
        )
    }

    func testEmptyTitleDoesNotLeadWithASeparator() {
        let label = model(title: "", pendingLabel: nil).accessibilityLabel
        XCTAssertEqual(label, "Needs approval, Studio Mac")
        XCTAssertFalse(label.hasPrefix(", "))
    }
}
