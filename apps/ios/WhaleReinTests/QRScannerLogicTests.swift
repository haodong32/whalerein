// Scanner logic that must be verifiable without camera hardware: payload
// recognition, duplicate debouncing, pairing-route filtering and the camera
// authorization contract consumed by the scanner view.

import AVFoundation
import Foundation
import QuartzCore
import SwiftUI
import Testing
#if canImport(UIKit)
import UIKit
#endif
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

    @Test("a malformed pairing payload reaches Core instead of being dropped by the scanner")
    func malformedPairingPayloadIsRoutedToCore() {
        // Invitation validation is Core's: the scanner only decides whether the
        // payload targets the pairing route, and `PairingSubmit` projects the
        // typed parse failure back to the flow.
        var recognizer = QRPayloadRecognizer()
        #expect(
            recognizer.accept(
                "whalerein://pair?access=https%3A%2F%2Fhost.example&token=short",
                now: now
            ) == .accepted(URL(string: "whalerein://pair?access=https%3A%2F%2Fhost.example&token=short")!)
        )
    }

    @Test("camera authorization maps every system status to a renderable state")
    func authorizationMapping() {
        #expect(QRCameraAuthorization(.authorized) == .authorized)
        #expect(QRCameraAuthorization(.denied) == .denied)
        #expect(QRCameraAuthorization(.restricted) == .restricted)
        #expect(QRCameraAuthorization(.notDetermined) == .notDetermined)
    }

    @Test("capture coordinator configures once and reuses session across begin/end cycles")
    func coordinatorConfiguresOnceAndReusesSession() {
        let driver = FakeCaptureSessionDriver()
        let coordinator = QRCaptureSessionCoordinator(driver: driver)

        coordinator.begin()
        #expect(driver.configureCount == 1)
        #expect(driver.startCount == 1)
        #expect(driver.isRunning)
        #expect(coordinator.shouldRun)

        // Idempotent while already running.
        coordinator.begin()
        #expect(driver.configureCount == 1)
        #expect(driver.startCount == 1)

        // Rapid end -> begin reuses the configured session without reconfiguring.
        coordinator.end()
        #expect(driver.stopCount == 1)
        #expect(!driver.isRunning)
        #expect(!coordinator.shouldRun)

        coordinator.begin()
        #expect(driver.configureCount == 1)
        #expect(driver.startCount == 2)
        #expect(driver.isRunning)
        #expect(coordinator.shouldRun)
    }

    @Test("capture coordinator recovers from OS interruption only while capture should run")
    func coordinatorRecoversOnlyWhenShouldRun() {
        let driver = FakeCaptureSessionDriver()
        let coordinator = QRCaptureSessionCoordinator(driver: driver)

        coordinator.begin()
        #expect(driver.startCount == 1)

        // Simulate iOS stopping the session during an interruption or media reset.
        driver.simulateExternalStop()
        #expect(!driver.isRunning)

        coordinator.recoverIfNeeded()
        #expect(driver.startCount == 2)
        #expect(driver.isRunning)

        // Once explicitly ended, late interruption-ended notifications must not restart it.
        coordinator.end()
        coordinator.recoverIfNeeded()
        #expect(driver.startCount == 2)
        #expect(!driver.isRunning)
    }

    @Test("capture coordinator retries configuration after an initial configuration failure")
    func coordinatorRetriesConfigurationAfterFailure() {
        let driver = FakeCaptureSessionDriver()
        driver.configureSucceeds = false
        let coordinator = QRCaptureSessionCoordinator(driver: driver)

        coordinator.begin()
        #expect(driver.configureCount == 1)
        #expect(driver.startCount == 0)
        #expect(!coordinator.isConfigured)

        driver.configureSucceeds = true
        coordinator.begin()
        #expect(driver.configureCount == 2)
        #expect(driver.startCount == 1)
        #expect(coordinator.isConfigured)
        #expect(driver.isRunning)
    }

    @MainActor
    @Test("AVCaptureQRCodeScanner keeps a single stable preview layer across end/begin")
    func avCaptureScannerKeepsStablePreviewLayer() {
        let scanner = AVCaptureQRCodeScanner()
        let initialLayer = scanner.previewLayer
        #expect(initialLayer != nil)

        scanner.end()
        #expect(scanner.previewLayer === initialLayer)

        scanner.begin { _ in }
        #expect(scanner.previewLayer === initialLayer)
    }

    #if canImport(UIKit)
    @MainActor
    @Test("scanner view keeps preview layer mounted and resumes payloads after pause/unpause")
    func scannerViewKeepsPreviewMountedAcrossPauseUnpause() async throws {
        let capture = LifecycleFakeQRCodeCapture()
        var accepted: [URL] = []
        let window: UIWindow
        if let scene = UIApplication.shared.connectedScenes.compactMap({ $0 as? UIWindowScene }).first {
            window = UIWindow(windowScene: scene)
            window.frame = CGRect(x: 0, y: 0, width: 390, height: 844)
        } else {
            window = UIWindow(frame: CGRect(x: 0, y: 0, width: 390, height: 844))
        }
        let makeView: (Bool) -> AnyView = { paused in
            AnyView(
                QRCodeScannerView(
                    capture: capture,
                    isPaused: paused,
                    onPairingLink: { accepted.append($0) },
                    onRequestManualEntry: {}
                )
                .environment(\.scenePhase, .active)
            )
        }
        let host = UIHostingController(rootView: makeView(false))
        window.rootViewController = host
        window.makeKeyAndVisible()
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(100))

        #expect(capture.beginCount == 1)
        #expect(capture.endCount == 0)
        #expect(capture.previewLayer?.superlayer != nil)

        // Opening the CA drawer pauses payload handling without tearing down the camera.
        host.rootView = makeView(true)
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(100))

        #expect(capture.endCount == 0)
        #expect(capture.previewLayer?.superlayer != nil)
        capture.emit(link)
        #expect(accepted.isEmpty)

        // Closing the CA drawer resumes scanning immediately with the same mounted preview layer.
        host.rootView = makeView(false)
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(100))

        #expect(capture.previewLayer?.superlayer != nil)
        capture.emit(link)
        #expect(accepted == [URL(string: link)!])

        // Clean up the temporary test window.
        window.isHidden = true
        window.rootViewController = nil
    }
    #endif
}

private final class FakeCaptureSessionDriver: QRCaptureSessionDriving, @unchecked Sendable {
    var isRunning = false
    var configureSucceeds = true
    var configureCount = 0
    var startCount = 0
    var stopCount = 0

    func configure() -> Bool {
        configureCount += 1
        return configureSucceeds
    }

    func startRunning() {
        startCount += 1
        isRunning = true
    }

    func stopRunning() {
        stopCount += 1
        isRunning = false
    }

    func simulateExternalStop() {
        isRunning = false
    }
}

@MainActor
private final class LifecycleFakeQRCodeCapture: QRCodeCapturing {
    var authorization: QRCameraAuthorization = .authorized
    private(set) var previewLayer: CALayer?
    private(set) var beginCount = 0
    private(set) var endCount = 0
    private var handler: (@MainActor (String) -> Void)?

    func requestAuthorization() async -> QRCameraAuthorization { authorization }

    func begin(onPayload: @escaping @MainActor (String) -> Void) {
        beginCount += 1
        handler = onPayload
        if previewLayer == nil {
            previewLayer = CALayer()
        }
    }

    func end() {
        endCount += 1
        handler = nil
    }

    func emit(_ payload: String) {
        handler?(payload)
    }
}
