// Presentation policy for the first-run notification permission prompt.
//
// At accessibility Dynamic Type sizes the copy and the two actions no longer
// fit a compact content-sized sheet without being compressed/truncated, so the
// prompt switches to a large, scrollable sheet. Standard sizes hug their
// measured content height.

import SwiftUI
import XCTest
@testable import WhaleRein

final class NotificationPermissionPromptTests: XCTestCase {
    func testAccessibilitySizesUseTheLargeSheet() {
        for size in [
            DynamicTypeSize.accessibility1,
            .accessibility2,
            .accessibility3,
            .accessibility4,
            .accessibility5,
        ] {
            XCTAssertTrue(
                NotificationPermissionPromptView.usesLargeSheet(for: size),
                "\(size) should use the large scrollable sheet"
            )
        }
    }

    func testStandardSizesUseCompactSheet() {
        for size in [
            DynamicTypeSize.xSmall,
            .small,
            .medium,
            .large,
            .xLarge,
            .xxLarge,
            .xxxLarge,
        ] {
            XCTAssertFalse(
                NotificationPermissionPromptView.usesLargeSheet(for: size),
                "\(size) should use the compact content-fitted sheet"
            )
        }
    }

    func testCompactDetentHeightRoundsUpPositiveMeasurementsAndFallsBackOtherwise() {
        XCTAssertEqual(
            NotificationPermissionPromptView.compactDetentHeight(for: 0),
            NotificationPermissionPromptView.fallbackCompactDetentHeight
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.compactDetentHeight(for: -12),
            NotificationPermissionPromptView.fallbackCompactDetentHeight
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.compactDetentHeight(for: .nan),
            NotificationPermissionPromptView.fallbackCompactDetentHeight
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.compactDetentHeight(for: .infinity),
            NotificationPermissionPromptView.fallbackCompactDetentHeight
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.compactDetentHeight(for: 284.2),
            285
        )
    }

    func testBottomPaddingAdaptsToSizeClassAndAccessibilitySheet() {
        XCTAssertEqual(
            NotificationPermissionPromptView.bottomPadding(for: .large, horizontalSizeClass: .compact),
            8
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.bottomPadding(for: .large, horizontalSizeClass: .regular),
            24
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.bottomPadding(
                for: .accessibility3, horizontalSizeClass: .compact
            ),
            16
        )
        XCTAssertEqual(
            NotificationPermissionPromptView.bottomPadding(
                for: .accessibility5, horizontalSizeClass: .regular
            ),
            16
        )
    }
}
