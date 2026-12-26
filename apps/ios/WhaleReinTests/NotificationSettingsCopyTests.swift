// The lock-screen title toggle is bound directly to
// `NotificationSettingsState.hidesTitleOnLockScreen`: ON hides the session
// title (the content views and the Notification Service Extension both read
// that flag). The localized label and privacy footnote must therefore describe
// the ON position as hiding the title, in both supported languages.

import Foundation
import XCTest
@testable import WhaleRein

final class NotificationSettingsCopyTests: XCTestCase {
    private func bundle(for language: String) throws -> Bundle {
        let path = try XCTUnwrap(Bundle.main.path(forResource: language, ofType: "lproj"))
        return try XCTUnwrap(Bundle(path: path))
    }

    private func value(_ key: L10nKey, in bundle: Bundle) -> String {
        bundle.localizedString(forKey: key.rawValue, value: nil, table: nil)
    }

    func testHideTitleToggleDescribesTheOnStateInBothLanguages() throws {
        let en = try bundle(for: "en")
        let zh = try bundle(for: "zh-Hans")

        let enLabel = value(.settingsNotificationsHideTitle, in: en)
        XCTAssertTrue(
            enLabel.localizedCaseInsensitiveContains("hide session title"),
            "the toggle is ON when hidesTitleOnLockScreen is true, so its label must say it hides the title; got: \(enLabel)"
        )
        XCTAssertFalse(
            enLabel.localizedCaseInsensitiveContains("show session title"),
            "a 'show session title' label is inverted against the ON state; got: \(enLabel)"
        )

        let zhLabel = value(.settingsNotificationsHideTitle, in: zh)
        XCTAssertTrue(zhLabel.contains("隐藏"), "zh-Hans label must describe hiding the title; got: \(zhLabel)")
        XCTAssertFalse(zhLabel.contains("显示"), "zh-Hans label must not describe showing the title; got: \(zhLabel)")

        let enNote = value(.settingsNotificationsPrivacyNote, in: en)
        XCTAssertTrue(
            enNote.localizedCaseInsensitiveContains("when on"),
            "the privacy footnote must explain that the ON state hides the title; got: \(enNote)"
        )
        XCTAssertFalse(
            enNote.localizedCaseInsensitiveContains("when off"),
            "the footnote must not claim the OFF state hides the title; got: \(enNote)"
        )

        let zhNote = value(.settingsNotificationsPrivacyNote, in: zh)
        XCTAssertTrue(zhNote.contains("开启后"), "zh-Hans footnote must explain the ON state; got: \(zhNote)")
        XCTAssertFalse(zhNote.contains("关闭后"), "zh-Hans footnote must not describe the OFF state; got: \(zhNote)")
    }
}
