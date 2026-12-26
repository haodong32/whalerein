// Presentation policy for the first-run notification permission prompt.
//
// At accessibility Dynamic Type sizes the copy and the two actions no longer
// fit a medium-detent sheet without being compressed/truncated, so the prompt
// switches to a large, scrollable sheet. Standard sizes keep the medium sheet.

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

    func testStandardSizesKeepTheMediumSheet() {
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
                "\(size) should keep the medium sheet"
            )
        }
    }
}
