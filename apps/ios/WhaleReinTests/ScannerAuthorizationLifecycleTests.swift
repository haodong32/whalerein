// Camera authorization refresh across foreground transitions.
//
// The pairing flow's "Open Settings" affordance only helps if returning from
// Settings re-reads the camera permission: a granted permission must upgrade
// the inline pairing-link form to the live scanner, and a revoked permission
// must stop the scanner instead of leaving a dead preview on screen.

import Combine
import Foundation
import SwiftUI
import Testing
import UIKit
@testable import WhaleRein

@MainActor
@Suite("Scanner authorization lifecycle", .serialized)
struct ScannerAuthorizationLifecycleTests {
    private func makeWindow() -> UIWindow {
        if let scene = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene }).first {
            let window = UIWindow(windowScene: scene)
            window.frame = CGRect(x: 0, y: 0, width: 390, height: 844)
            return window
        }
        return UIWindow(frame: CGRect(x: 0, y: 0, width: 390, height: 844))
    }

    private func makeFlowModel() throws -> StandalonePairingFlowModel {
        StandalonePairingFlowModel(
            bridge: try AppStateBridge.scenario("conversation.idle-ready"),
            hasCA: false,
            actions: StandalonePairingFlowActions(
                importCA: { _ in nil },
                removeCA: { nil }
            )
        )
    }

    @MainActor
    @Test("granting camera access in Settings upgrades the pairing flow to the live scanner on return")
    func grantingCameraInSettingsStartsScanner() async throws {
        let capture = LifecycleFakeQRCodeCapture()
        capture.authorization = .denied
        let model = try makeFlowModel()
        let driver = ScenePhaseDriver()
        let window = makeWindow()
        let host = UIHostingController(
            rootView: PairingFlowSceneHarness(
                driver: driver,
                capture: capture,
                model: model
            )
        )
        window.rootViewController = host
        window.makeKeyAndVisible()
        defer {
            window.isHidden = true
            window.rootViewController = nil
        }
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(150))

        #expect(
            capture.beginCount == 0,
            "a denied camera renders the inline pairing-link form, not a live scanner"
        )

        // The user taps "Open Settings", grants camera access there, and returns.
        driver.phase = .background
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(150))
        capture.authorization = .authorized
        driver.phase = .active
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(300))

        #expect(
            capture.beginCount == 1,
            "returning active after granting camera access must start the live scanner"
        )
    }

    @MainActor
    @Test("revoking camera access in Settings stops the scanner and reports the new authorization")
    func revokingCameraInSettingsStopsScanner() async throws {
        let capture = LifecycleFakeQRCodeCapture()
        capture.authorization = .authorized
        let driver = ScenePhaseDriver()
        var reported: [QRCameraAuthorization] = []
        let window = makeWindow()
        let host = UIHostingController(
            rootView: ScannerSceneHarness(
                driver: driver,
                capture: capture,
                onAuthorizationChange: { reported.append($0) }
            )
        )
        window.rootViewController = host
        window.makeKeyAndVisible()
        defer {
            window.isHidden = true
            window.rootViewController = nil
        }
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(150))

        #expect(capture.beginCount == 1)
        #expect(reported.last == .authorized)

        driver.phase = .background
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(150))
        #expect(capture.endCount >= 1, "backgrounding stops the camera session")

        capture.authorization = .denied
        driver.phase = .active
        host.view.layoutIfNeeded()
        try await Task.sleep(for: .milliseconds(300))

        #expect(
            reported.last == .denied,
            "the view must report the revoked authorization so the parent leaves the scanner"
        )
        #expect(
            capture.beginCount == 1,
            "returning active with revoked camera access must not restart capture"
        )
    }
}

@MainActor
private final class ScenePhaseDriver: ObservableObject {
    @Published var phase: ScenePhase = .active
}

@MainActor
private struct PairingFlowSceneHarness: View {
    @ObservedObject var driver: ScenePhaseDriver
    let capture: LifecycleFakeQRCodeCapture
    let model: StandalonePairingFlowModel

    var body: some View {
        StandalonePairingFlowView(
            model: model,
            capture: capture,
            hasClipboardStrings: { false },
            onCancel: {}
        )
        .environment(\.scenePhase, driver.phase)
    }
}

@MainActor
private struct ScannerSceneHarness: View {
    @ObservedObject var driver: ScenePhaseDriver
    let capture: LifecycleFakeQRCodeCapture
    let onAuthorizationChange: (QRCameraAuthorization) -> Void

    var body: some View {
        QRCodeScannerView(
            capture: capture,
            isPaused: false,
            onPairingLink: { _ in },
            onRequestManualEntry: {},
            onAuthorizationChange: onAuthorizationChange
        )
        .environment(\.scenePhase, driver.phase)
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
}
