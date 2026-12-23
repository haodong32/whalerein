// Scanner logic that must be verifiable without camera hardware: payload
// recognition, duplicate debouncing, pairing-route filtering and the camera
// authorization contract consumed by the scanner view.

import AVFoundation
import Foundation
import Testing
@testable import WhaleRein

@Suite("QR scanner recognition")
struct QRScannerLogicTests {
    private let link =
        "whalerein://pair?access=https%3A%2F%2Fhost.example&token=token-1234&host=host-a"
    private let now = Date(timeIntervalSince1970: 1_000)

    @Test("a pairing payload is accepted once and debounced while it stays in frame")
    func acceptsAndDebounces() {
        var recognizer = QRPayloadRecognizer(debounce: 2)
        #expect(recognizer.accept(link, now: now) == .accepted(URL(string: link)!))
        #expect(recognizer.accept(link, now: now.addingTimeInterval(1)) == .duplicate)
        #expect(
            recognizer.accept(link, now: now.addingTimeInterval(3))
                == .accepted(URL(string: link)!),
            "the same code may be scanned again after the debounce window"
        )
    }

    @Test("a different pairing payload is accepted immediately")
    func differentPayloadIsAccepted() {
        var recognizer = QRPayloadRecognizer(debounce: 5)
        let other = "whalerein://pair?access=https%3A%2F%2Fother.example&token=token-5678&host=host-b"
        #expect(recognizer.accept(link, now: now) == .accepted(URL(string: link)!))
        #expect(
            recognizer.accept(other, now: now.addingTimeInterval(0.5))
                == .accepted(URL(string: other)!)
        )
    }

    @Test("non-pairing payloads are ignored")
    func ignoresUnrelatedPayloads() {
        var recognizer = QRPayloadRecognizer()
        #expect(recognizer.accept("https://example.com/sessions/abc", now: now) == .ignored)
        #expect(recognizer.accept("whalerein://session/abc", now: now) == .ignored)
        #expect(recognizer.accept("   ", now: now) == .ignored)
    }

    @Test("a malformed pairing payload reports the parse error instead of being dropped")
    func malformedPairingPayloadReportsError() {
        var recognizer = QRPayloadRecognizer()
        #expect(
            recognizer.accept(
                "whalerein://pair?access=https%3A%2F%2Fhost.example&token=short",
                now: now
            ) == .invalid(.malformed)
        )
    }

    @Test("camera authorization maps every system status to a renderable state")
    func authorizationMapping() {
        #expect(QRCameraAuthorization(.authorized) == .authorized)
        #expect(QRCameraAuthorization(.denied) == .denied)
        #expect(QRCameraAuthorization(.restricted) == .restricted)
        #expect(QRCameraAuthorization(.notDetermined) == .notDetermined)
    }
}
