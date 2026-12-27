// Remote alert push decisions used by the Notification Service Extension.
//
// The extension target is not compiled into a unit target; the decisions it
// makes (title, body, routing-id injection and exactly-once delivery) live in
// `SharedLiveActivity` so the app-hosted tests exercise the same code the
// extension runs. The extension keeps only OS glue.

import Foundation
import XCTest
@testable import WhaleRein

final class NotificationPushPlanTests: XCTestCase {
    private let routeKey = String(repeating: "a", count: 32)
    private let eventId = String(repeating: "b", count: 32)

    private func payload(
        phase: SessionActivityPhaseValue = .awaitingApproval
    ) -> WhalereinPushPayload {
        WhalereinPushPayload(routeKey: routeKey, eventId: eventId, phase: phase)
    }

    private func entry(title: String = "Fix the failing build") -> NotificationMetadataEntry {
        NotificationMetadataEntry(
            hostId: "host-1",
            sessionId: "session-1",
            title: title,
            workspaceLabel: "whalerein",
            hostLabel: "MacBook",
            agentLabel: "DSH",
            updatedAt: 1
        )
    }

    func testPlanUsesTheLocalTitleBodyKeyAndRoutingIds() {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .awaitingApproval),
            metadata: entry(),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(plan.title, "Fix the failing build")
        XCTAssertEqual(plan.bodyLocalizationKey, "PUSH_APPROVAL_REQUIRED_BODY")
        XCTAssertEqual(plan.threadIdentifier, routeKey)
        XCTAssertEqual(
            plan.routing,
            NotificationPushRouting(hostId: "host-1", sessionId: "session-1", routeKey: routeKey)
        )
        let content = plan.resolvedContent(fallbackTitle: "Fallback") { $0 }
        XCTAssertEqual(content.threadIdentifier, routeKey)
    }

    func testPrivacySwitchHidesTheTitleButKeepsRouting() {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .awaitingApproval),
            metadata: entry(),
            hidesTitleOnLockScreen: true
        )
        XCTAssertNil(plan.title)
        XCTAssertEqual(plan.bodyLocalizationKey, "PUSH_APPROVAL_REQUIRED_BODY")
        XCTAssertEqual(plan.routing?.hostId, "host-1")
        XCTAssertEqual(plan.routing?.sessionId, "session-1")
        XCTAssertEqual(plan.routing?.routeKey, routeKey)
    }

    func testMissingMetadataUsesTheGenericTitleAndNoRouting() {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .awaitingQuestion),
            metadata: nil,
            hidesTitleOnLockScreen: false
        )
        XCTAssertNil(plan.title)
        XCTAssertEqual(plan.bodyLocalizationKey, "PUSH_QUESTION_BODY")
        XCTAssertNil(plan.routing)
    }

    func testBlankMetadataTitleFallsBackToTheGenericTitle() {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .running),
            metadata: entry(title: "   "),
            hidesTitleOnLockScreen: false
        )
        XCTAssertNil(plan.title)
        XCTAssertEqual(plan.bodyLocalizationKey, "PUSH_FALLBACK_BODY")
        XCTAssertEqual(plan.routing?.hostId, "host-1")
    }

    func testEveryPhaseMapsToItsExtensionBodyKey() {
        let expected: [(SessionActivityPhaseValue, String)] = [
            (.awaitingApproval, "PUSH_APPROVAL_REQUIRED_BODY"),
            (.awaitingQuestion, "PUSH_QUESTION_BODY"),
            (.completed, "PUSH_COMPLETED_BODY"),
            (.failed, "PUSH_FAILED_BODY"),
            (.running, "PUSH_FALLBACK_BODY"),
        ]
        for (phase, key) in expected {
            let plan = NotificationPushEnrichment.plan(
                payload: payload(phase: phase),
                metadata: nil,
                hidesTitleOnLockScreen: false
            )
            XCTAssertEqual(plan.bodyLocalizationKey, key, "\(phase)")
        }
    }

    func testExtensionCatalogDefinesEveryKeyThePlanEmitsInBothLanguages() throws {
        let catalog = try extensionCatalog()
        var keys = [
            "PUSH_FALLBACK_TITLE",
            "PUSH_APPROVAL_REQUIRED_BODY",
            "PUSH_QUESTION_BODY",
            "PUSH_COMPLETED_BODY",
            "PUSH_FAILED_BODY",
            "PUSH_FALLBACK_BODY",
        ]
        for phase in [
            SessionActivityPhaseValue.awaitingApproval,
            .awaitingQuestion,
            .completed,
            .failed,
            .running,
        ] {
            keys.append(payload(phase: phase).bodyLocalizationKey)
        }
        for key in Set(keys) {
            let localizations = try XCTUnwrap(
                catalog[key]?["localizations"] as? [String: Any],
                "\(key) missing from the extension catalog"
            )
            for language in ["en", "zh-Hans"] {
                let languageTable = try XCTUnwrap(
                    localizations[language] as? [String: Any],
                    "\(key) missing \(language) in the extension catalog"
                )
                let unit = try XCTUnwrap(
                    languageTable["stringUnit"] as? [String: Any],
                    "\(key) missing \(language) stringUnit in the extension catalog"
                )
                let value = try XCTUnwrap(unit["value"] as? String)
                XCTAssertFalse(value.isEmpty, "\(key) \(language) is empty")
            }
        }
    }

    // MARK: - Exactly-once delivery

    func testGateDeliversOnceAndIgnoresLaterDeliveries() {
        var gate = NotificationDeliveryGate<String>()
        var received: [String] = []
        gate.begin { received.append($0) }
        gate.remember("first")
        gate.deliver("enriched")
        gate.deliver("second")
        gate.deliverBestAttempt()
        XCTAssertEqual(received, ["enriched"])
        XCTAssertTrue(gate.hasDelivered)
    }

    func testGateDeliversTheBestAttemptWhenTimeExpires() {
        var gate = NotificationDeliveryGate<String>()
        var received: [String] = []
        gate.begin { received.append($0) }
        gate.remember("best")
        gate.deliverBestAttempt()
        gate.deliver("late")
        XCTAssertEqual(received, ["best"])
        XCTAssertTrue(gate.hasDelivered)
    }

    func testGateDoesNothingBeforeBeginOrWithoutARememberedAttempt() {
        var gate = NotificationDeliveryGate<String>()
        var received: [String] = []
        gate.deliver("stray")
        gate.deliverBestAttempt()
        XCTAssertTrue(received.isEmpty)
        gate.begin { received.append($0) }
        gate.deliverBestAttempt()
        XCTAssertTrue(received.isEmpty)
        XCTAssertFalse(gate.hasDelivered)
    }

    func testGateResetsWhenANewDeliveryBegins() {
        var gate = NotificationDeliveryGate<String>()
        var received: [String] = []
        gate.begin { received.append($0) }
        gate.remember("old")
        gate.deliver("old-enriched")

        gate.begin { received.append($0) }
        XCTAssertFalse(gate.hasDelivered)
        gate.deliverBestAttempt()
        XCTAssertEqual(received, ["old-enriched"])
        gate.remember("new")
        gate.deliverBestAttempt()
        XCTAssertEqual(received, ["old-enriched", "new"])
    }

    // MARK: - Resolved content and tap identity

    func testResolvedContentUsesTheLocalTitleBodyKeyAndRoutingEntries() {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .awaitingApproval),
            metadata: entry(),
            hidesTitleOnLockScreen: false
        )
        let content = plan.resolvedContent(fallbackTitle: "Fallback title") { "loc:\($0)" }
        XCTAssertEqual(content.title, "Fix the failing build")
        XCTAssertEqual(content.body, "loc:PUSH_APPROVAL_REQUIRED_BODY")
        XCTAssertEqual(
            content.routingUserInfo,
            [
                NotificationPushUserInfo.hostId: "host-1",
                NotificationPushUserInfo.sessionId: "session-1",
                NotificationPushUserInfo.routeKey: routeKey,
            ]
        )
    }

    func testResolvedContentFallsBackToTheGenericTitleWhenPrivacyHidesOrMetadataIsMissing() {
        let privacy = NotificationPushEnrichment.plan(
            payload: payload(phase: .completed),
            metadata: entry(),
            hidesTitleOnLockScreen: true
        )
        let privacyContent = privacy.resolvedContent(fallbackTitle: "Generic title") { _ in "body" }
        XCTAssertEqual(privacyContent.title, "Generic title")
        XCTAssertEqual(privacyContent.routingUserInfo[NotificationPushUserInfo.hostId], "host-1")

        let missing = NotificationPushEnrichment.plan(
            payload: payload(phase: .completed),
            metadata: nil,
            hidesTitleOnLockScreen: false
        )
        let missingContent = missing.resolvedContent(fallbackTitle: "Generic title") { _ in "body" }
        XCTAssertEqual(missingContent.title, "Generic title")
        XCTAssertTrue(missingContent.routingUserInfo.isEmpty)
    }

    /// The extension writes the routing ids and the app's `NotificationRoute`
    /// reads them on a tap; this round trip fails if either side renames a
    /// `userInfo` key, and proves unrelated payload keys are preserved.
    func testApplyingRoutingPreservesUserInfoAndRoundTripsThroughTheAppRouter() throws {
        let plan = NotificationPushEnrichment.plan(
            payload: payload(phase: .awaitingApproval),
            metadata: entry(),
            hidesTitleOnLockScreen: true
        )
        let content = plan.resolvedContent(fallbackTitle: "Generic title") { _ in "body" }
        let original: [AnyHashable: Any] = [
            "aps": ["mutable-content": 1],
            WhalereinPushPayload.dictionaryKey: ["v": 1],
        ]
        let merged = content.applying(to: original)
        XCTAssertNotNil(merged["aps"])
        XCTAssertNotNil(merged[WhalereinPushPayload.dictionaryKey])

        let route = try XCTUnwrap(NotificationRoute(userInfo: merged))
        XCTAssertEqual(route.routeKey, routeKey)
        XCTAssertEqual(route.hostId, "host-1")
        XCTAssertEqual(route.sessionId, "session-1")

        // Without metadata there is nothing to attach and the extension keeps
        // the delivery's existing userInfo untouched.
        let missing = NotificationPushEnrichment.plan(
            payload: payload(phase: .running),
            metadata: nil,
            hidesTitleOnLockScreen: false
        ).resolvedContent(fallbackTitle: "Generic title") { _ in "body" }
        XCTAssertTrue(missing.routingUserInfo.isEmpty)
        let untouched = missing.applying(to: original)
        XCTAssertNil(untouched[NotificationPushUserInfo.routeKey])
        XCTAssertNil(untouched[NotificationPushUserInfo.hostId])
        XCTAssertNil(untouched[NotificationPushUserInfo.sessionId])
    }

    // MARK: - Helpers

    private func extensionCatalog() throws -> [String: [String: Any]] {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<6 {
            let candidate = directory.appendingPathComponent(
                "WhaleReinNotificationService/Resources/Localizable.xcstrings"
            )
            if FileManager.default.fileExists(atPath: candidate.path) {
                let data = try Data(contentsOf: candidate)
                let document = try XCTUnwrap(
                    try JSONSerialization.jsonObject(with: data) as? [String: Any]
                )
                return try XCTUnwrap(document["strings"] as? [String: [String: Any]])
            }
            directory.deleteLastPathComponent()
        }
        throw NSError(
            domain: "NotificationPushPlanTests",
            code: 1,
            userInfo: [NSLocalizedDescriptionKey: "extension Localizable.xcstrings not found"]
        )
    }
}
