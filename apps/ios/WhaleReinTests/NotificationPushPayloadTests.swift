// Notification Service Extension payload contract: valid enrichment, generic
// fallback, privacy switch and malformed-payload behavior.
//
// These exercise the shared `SharedLiveActivity` types the extension compiles,
// so the decisions are covered without building the extension bundle.

import Foundation
import XCTest
@testable import WhaleRein

final class NotificationPushPayloadTests: XCTestCase {
    private let routeKey = String(repeating: "a", count: 32)
    private let eventId = String(repeating: "b", count: 32)

    private func userInfo(
        v: Any = 1,
        routeKey: Any? = nil,
        eventId: Any? = nil,
        phase: Any? = "awaiting_approval",
        extra: [String: Any] = [:]
    ) -> [AnyHashable: Any] {
        var section: [String: Any] = ["v": v]
        if let routeKey { section["route_key"] = routeKey } else { section["route_key"] = self.routeKey }
        if let eventId { section["event_id"] = eventId } else { section["event_id"] = self.eventId }
        if let phase { section["phase"] = phase }
        for (key, value) in extra { section[key] = value }
        return ["aps": ["mutable-content": 1], "whalerein": section]
    }

    func testValidPayloadParsesTheDesensitizedFacts() {
        let payload = WhalereinPushPayload.parse(userInfo: userInfo())
        XCTAssertEqual(payload?.routeKey, routeKey)
        XCTAssertEqual(payload?.eventId, eventId)
        XCTAssertEqual(payload?.phase, .awaitingApproval)
        XCTAssertEqual(payload?.bodyLocalizationKey, "PUSH_APPROVAL_REQUIRED_BODY")

        let completed = WhalereinPushPayload.parse(userInfo: userInfo(phase: "completed"))
        XCTAssertEqual(completed?.phase, .completed)
        XCTAssertEqual(completed?.bodyLocalizationKey, "PUSH_COMPLETED_BODY")
    }

    func testMalformedPayloadsAreRejected() {
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: ["aps": [:] as [String: Any]]))
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: ["whalerein": "not a dict"]))
        // Foreign schema version.
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: userInfo(v: 2)))
        // Missing fields.
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: userInfo(routeKey: NSNull())))
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: userInfo(phase: nil)))
        // Invalid identifiers: wrong length, uppercase, non-hex.
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: userInfo(routeKey: "short")))
        XCTAssertNil(
            WhalereinPushPayload.parse(
                userInfo: userInfo(routeKey: String(repeating: "A", count: 32))
            )
        )
        XCTAssertNil(
            WhalereinPushPayload.parse(
                userInfo: userInfo(eventId: String(repeating: "z", count: 32))
            )
        )
        // Unknown phase label.
        XCTAssertNil(WhalereinPushPayload.parse(userInfo: userInfo(phase: "exploded")))
    }

    func testIdentifierGrammarIsFixedLengthLowercaseHex() {
        XCTAssertTrue(WhalereinPushPayload.isValidIdentifier(routeKey))
        XCTAssertFalse(WhalereinPushPayload.isValidIdentifier(""))
        XCTAssertFalse(WhalereinPushPayload.isValidIdentifier(String(repeating: "a", count: 31)))
        XCTAssertFalse(WhalereinPushPayload.isValidIdentifier(String(repeating: "g", count: 32)))
    }

    func testEnrichmentUsesTheLocalTitle() {
        let entry = NotificationMetadataEntry(
            hostId: "host-1",
            sessionId: "session-1",
            title: "Fix the failing build",
            workspaceLabel: "whalerein",
            hostLabel: "MacBook",
            agentLabel: "DSH",
            updatedAt: 1
        )
        XCTAssertEqual(
            NotificationPushEnrichment.enrichedTitle(
                metadata: entry,
                hidesTitleOnLockScreen: false
            ),
            "Fix the failing build"
        )
    }

    func testPrivacySwitchAndMissingMetadataFallBack() {
        let entry = NotificationMetadataEntry(
            hostId: "host-1",
            sessionId: "session-1",
            title: "Secret title",
            workspaceLabel: nil,
            hostLabel: "MacBook",
            agentLabel: nil,
            updatedAt: 1
        )
        XCTAssertNil(
            NotificationPushEnrichment.enrichedTitle(
                metadata: entry,
                hidesTitleOnLockScreen: true
            ),
            "the lock-screen privacy switch always wins"
        )
        XCTAssertNil(
            NotificationPushEnrichment.enrichedTitle(
                metadata: nil,
                hidesTitleOnLockScreen: false
            )
        )
        let blank = NotificationMetadataEntry(
            hostId: "host-1",
            sessionId: "session-1",
            title: "   ",
            workspaceLabel: nil,
            hostLabel: "MacBook",
            agentLabel: nil,
            updatedAt: 1
        )
        XCTAssertNil(
            NotificationPushEnrichment.enrichedTitle(metadata: blank, hidesTitleOnLockScreen: false)
        )
    }

    func testAppGroupResolutionIsChannelScoped() {
        XCTAssertEqual(WhaleReinAppGroup.identifier(forChannel: "preview"), WhaleReinAppGroup.preview)
        XCTAssertEqual(WhaleReinAppGroup.identifier(forChannel: "dev"), WhaleReinAppGroup.standard)
        XCTAssertEqual(WhaleReinAppGroup.identifier(forChannel: "prod"), WhaleReinAppGroup.standard)
        XCTAssertEqual(WhaleReinAppGroup.identifier(forChannel: nil), WhaleReinAppGroup.standard)
        XCTAssertEqual(WhaleReinAppGroup.identifier(forChannel: " unknown "), WhaleReinAppGroup.standard)
    }

    func testCrossInstanceMetadataLookupFindsTheRouteKey() throws {
        let directory = try NotificationTestSupport.makeDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let other = NotificationMetadataStore(containerURL: directory, instanceId: "prod-instance")
        try other.upsert(
            routeKey: routeKey,
            hostId: "host-1",
            sessionId: "session-1",
            title: "Enriched title",
            workspaceLabel: nil,
            hostLabel: "MacBook",
            agentLabel: nil
        )
        // The extension does not know the active instance id; it must still find
        // the entry in another bucket.
        let extensionStore = NotificationMetadataStore(
            containerURL: directory,
            instanceId: "notification-service"
        )
        XCTAssertEqual(try extensionStore.entry(forRouteKey: routeKey)?.title, "Enriched title")
        XCTAssertNil(try extensionStore.entry(forRouteKey: String(repeating: "c", count: 32)))
    }
}
