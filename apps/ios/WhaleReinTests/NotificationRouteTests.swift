// Notification routing identity for local and remote alert deliveries.
//
// A local notification (and a remote copy the extension enriched from the App
// Group metadata) carries the route key plus the Host/session ids. A valid
// remote copy whose metadata was missing on this device carries only the route
// key: it must still present a foreground banner, while a tap can only fall
// back to the session list instead of opening a foreign session.

import Foundation
import XCTest
@testable import WhaleRein

final class NotificationRouteTests: XCTestCase {
    private func remotePayload(
        routeKey: String = "0123456789abcdef0123456789abcdef"
    ) -> [AnyHashable: Any] {
        [
            WhalereinPushPayload.dictionaryKey: [
                "v": 1,
                "route_key": routeKey,
                "event_id": "fedcba9876543210fedcba9876543210",
                "phase": "awaiting_approval",
            ],
        ]
    }

    func testParsesEnrichedRoute() throws {
        let route = try XCTUnwrap(NotificationRoute(userInfo: [
            NotificationRoute.routeKeyKey: "11111111111111111111111111111111",
            NotificationRoute.hostIdKey: "host-1",
            NotificationRoute.sessionIdKey: "session-1",
        ]))
        XCTAssertEqual(route.routeKey, "11111111111111111111111111111111")
        XCTAssertEqual(route.hostId, "host-1")
        XCTAssertEqual(route.sessionId, "session-1")
    }

    func testRouteKeyOnlyRemoteAlertParsesWithoutSessionIdentity() throws {
        let routeKey = "0123456789abcdef0123456789abcdef"
        let route = try XCTUnwrap(NotificationRoute(userInfo: remotePayload(routeKey: routeKey)))
        XCTAssertEqual(route.routeKey, routeKey)
        XCTAssertNil(route.hostId)
        XCTAssertNil(route.sessionId)
    }

    func testTopLevelRouteKeyWithoutSessionIdentityIsRoutable() throws {
        let route = try XCTUnwrap(NotificationRoute(userInfo: [
            NotificationRoute.routeKeyKey: "33333333333333333333333333333333",
        ]))
        XCTAssertEqual(route.routeKey, "33333333333333333333333333333333")
        XCTAssertNil(route.hostId)
        XCTAssertNil(route.sessionId)
    }

    func testForeignOrMalformedPayloadIsNotRoutable() {
        XCTAssertNil(NotificationRoute(userInfo: [:]))
        XCTAssertNil(NotificationRoute(userInfo: ["aps": ["alert": "hello"]]))
        XCTAssertNil(NotificationRoute(userInfo: [
            WhalereinPushPayload.dictionaryKey: [
                "v": 1,
                "route_key": "too-short",
                "event_id": "fedcba9876543210fedcba9876543210",
                "phase": "awaiting_approval",
            ],
        ]))
        XCTAssertNil(NotificationRoute(userInfo: [
            NotificationRoute.routeKeyKey: "",
            NotificationRoute.hostIdKey: "host-1",
            NotificationRoute.sessionIdKey: "session-1",
        ]))
    }
}
