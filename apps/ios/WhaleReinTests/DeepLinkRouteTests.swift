// Deep-link codec contract shared by notifications, Live Activities and the app
// router. Ids round-trip, malformed links are rejected, and nothing is logged.

import Foundation
import XCTest
@testable import WhaleRein

final class DeepLinkRouteTests: XCTestCase {
    func testSessionRouteRoundTrips() throws {
        let route = DeepLinkRoute(target: .session(hostId: "host-1", sessionId: "session-1"))
        let parsed = try XCTUnwrap(DeepLinkRoute(url: route.url))
        XCTAssertEqual(parsed, route)
        XCTAssertEqual(parsed.url.scheme, "whalerein")
        XCTAssertEqual(parsed.url.host, "session")
    }

    func testPercentEncodedIdentifiersRoundTrip() throws {
        let hostId = "host with space/and&symbols=1"
        let sessionId = "session?with#reserved%chars"
        let route = DeepLinkRoute(target: .session(hostId: hostId, sessionId: sessionId))
        let parsed = try XCTUnwrap(DeepLinkRoute(url: route.url))
        guard case let .session(parsedHost, parsedSession, parsedFocus) = parsed.target else {
            return XCTFail("expected a session target")
        }
        XCTAssertEqual(parsedHost, hostId)
        XCTAssertEqual(parsedSession, sessionId)
        XCTAssertNil(parsedFocus)
    }

    func testRejectsWrongScheme() {
        let url = URL(string: "https://session?host=h&session=s")!
        XCTAssertNil(DeepLinkRoute(url: url))
    }

    func testRejectsWrongHost() {
        let url = URL(string: "whalerein://conversation?host=h&session=s")!
        XCTAssertNil(DeepLinkRoute(url: url))
    }

    func testRejectsMissingQueryItem() {
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session?host=h")!))
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session?host=h&session=")!))
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session")!))
    }

    func testRejectsDuplicateQueryItem() {
        let url = URL(string: "whalerein://session?host=a&host=b&session=s")!
        XCTAssertNil(DeepLinkRoute(url: url))
        let duplicateSession = URL(string: "whalerein://session?host=a&session=s&session=t")!
        XCTAssertNil(DeepLinkRoute(url: duplicateSession))
    }

    func testRejectsUnknownQueryItem() {
        let url = URL(string: "whalerein://session?host=h&session=s&extra=1")!
        XCTAssertNil(DeepLinkRoute(url: url))
    }

    func testRejectsOversizedIdentifiers() {
        let oversizedHost = String(repeating: "h", count: DeepLinkRoute.maximumIdentifierBytes + 1)
        let url = URL(string: "whalerein://session?host=\(oversizedHost)&session=s")!
        XCTAssertNil(DeepLinkRoute(url: url))

        let oversizedSession = String(repeating: "s", count: DeepLinkRoute.maximumIdentifierBytes + 1)
        let second = URL(string: "whalerein://session?host=h&session=\(oversizedSession)")!
        XCTAssertNil(DeepLinkRoute(url: second))
    }

    func testAcceptsMaximumSizedIdentifiers() {
        let host = String(repeating: "h", count: DeepLinkRoute.maximumIdentifierBytes)
        let session = String(repeating: "s", count: DeepLinkRoute.maximumIdentifierBytes)
        let url = URL(string: "whalerein://session?host=\(host)&session=\(session)")!
        XCTAssertNotNil(DeepLinkRoute(url: url))
    }

    func testRejectsPathAndFragment() {
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session/path?host=h&session=s")!))
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session#fragment?host=h&session=s")!))
    }

    func testRouteHasStableEquality() {
        let first = DeepLinkRoute(target: .session(hostId: "h", sessionId: "s"))
        let second = DeepLinkRoute(target: .session(hostId: "h", sessionId: "s"))
        let other = DeepLinkRoute(target: .session(hostId: "h", sessionId: "t"))
        XCTAssertEqual(first, second)
        XCTAssertNotEqual(first, other)
    }

    func testSessionRouteFocusRoundTripsAndRejectsInvalidValues() throws {
        let approval = DeepLinkRoute(target: .session(hostId: "h", sessionId: "s", focus: .approval))
        XCTAssertEqual(try XCTUnwrap(DeepLinkRoute(url: approval.url)), approval)

        let question = DeepLinkRoute(target: .session(hostId: "h", sessionId: "s", focus: .question))
        XCTAssertEqual(try XCTUnwrap(DeepLinkRoute(url: question.url)), question)

        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session?host=h&session=s&focus=unknown")!))
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session?host=h&session=s&focus=")!))
        XCTAssertNil(DeepLinkRoute(url: URL(string: "whalerein://session?host=h&session=s&focus=approval&focus=question")!))
    }
}
