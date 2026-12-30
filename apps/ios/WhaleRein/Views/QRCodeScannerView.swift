// Camera-first pairing surface.
//
// The live viewfinder is the primary control; clipboard and manual entry are
// secondary. When the camera is denied, restricted or absent (Simulator) the
// view degrades in place to guidance plus a manual-paste action, so the flow
// never dead-ends. Recognition and debouncing live in `QRPayloadRecognizer`.

import AVFoundation
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

struct QRCodeScannerView: View {
    var isPaused: Bool = false
    var hidesScanHint: Bool = false
    var onPairingLink: (URL) -> Void
    var onRequestManualEntry: () -> Void
    var onAuthorizationChange: ((QRCameraAuthorization) -> Void)? = nil

    @Environment(\.scenePhase) private var scenePhase
    private let injectedCapture: (any QRCodeCapturing)?
    @State private var ownedCapture: (any QRCodeCapturing)?
    @State private var previewLayer: CALayer?
    @State private var authorization: QRCameraAuthorization
    @State private var recognizer = QRPayloadRecognizer()
    @State private var isCaptureActive = false
    /// Mirrors `isPaused` inside `@State` storage so the long-lived
    /// `capture.begin` callback reads the live pause state rather than the
    /// struct value captured when capture started.
    @State private var isRecognitionPaused: Bool

    @MainActor
    init(
        capture: (any QRCodeCapturing)? = nil,
        isPaused: Bool = false,
        hidesScanHint: Bool = false,
        onPairingLink: @escaping (URL) -> Void,
        onRequestManualEntry: @escaping () -> Void,
        onAuthorizationChange: ((QRCameraAuthorization) -> Void)? = nil
    ) {
        self.injectedCapture = capture
        _authorization = State(
            initialValue: capture?.authorization ?? AVCaptureQRCodeScanner.currentAuthorization
        )
        _previewLayer = State(initialValue: capture?.previewLayer)
        _isRecognitionPaused = State(initialValue: isPaused)
        self.isPaused = isPaused
        self.hidesScanHint = hidesScanHint
        self.onPairingLink = onPairingLink
        self.onRequestManualEntry = onRequestManualEntry
        self.onAuthorizationChange = onAuthorizationChange
    }

    var body: some View {
        Group {
            switch authorization {
            case .authorized:
                scanner
            case .notDetermined:
                requesting
            case .denied, .restricted, .unavailable:
                Color.clear
            }
        }
        .onAppear {
            onAuthorizationChange?(authorization)
        }
        .onChange(of: authorization) { _, next in
            onAuthorizationChange?(next)
        }
        .onChange(of: isPaused) { _, paused in
            isRecognitionPaused = paused
            // Keep the live camera session running while a half-height sheet
            // (such as CA setup) is open; `isRecognitionPaused` gates payload
            // delivery so the viewfinder never flashes black or loses its layer.
            if !paused {
                beginCaptureIfReady()
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                // The user can change camera permission in Settings while the
                // app is backgrounded; re-probe before deciding to capture.
                refreshAuthorization()
                beginCaptureIfReady()
            } else if phase == .background {
                stopCapture()
            }
        }
        .onDisappear {
            stopCapture()
        }
    }

    private var scanner: some View {
        ZStack {
            CameraPreviewLayerView(layer: previewLayer)
                .ignoresSafeArea()

            // Dark translucent scrim with a clean centered cutout and corner
            // brackets sharing the exact same full-screen coordinate space.
            ZStack {
                ScannerScrimOverlay(cutoutSize: 248, cornerRadius: 24, verticalOffset: -48)
                ScannerReticle()
                    .frame(width: 248, height: 248)
                    .offset(y: -48)
            }
            .ignoresSafeArea()

            VStack(spacing: 6) {
                Text(L10n.standalonePairingScanTitle.key)
                    .font(.headline)
                    .foregroundStyle(.white)
                Text(L10n.standalonePairingScanHint.key)
                    .font(.subheadline)
                    .foregroundStyle(.white.opacity(0.82))
                    .multilineTextAlignment(.center)
            }
            .padding(.horizontal, 32)
            .frame(maxWidth: 340)
            .offset(y: 126)
            .opacity(hidesScanHint ? 0 : 1)
            .animation(.easeInOut(duration: 0.2), value: hidesScanHint)

        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color.black.ignoresSafeArea())
        .toolbarColorScheme(.dark, for: .navigationBar)
        .onAppear(perform: beginCaptureIfReady)
        .accessibilityIdentifier("standalone.scanner")
    }

    private var requesting: some View {
        VStack(spacing: 14) {
            ProgressView()
                .controlSize(.large)
            Text(L10n.standalonePairingScanTitle.key)
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding(32)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task {
            let capture = resolveCapture()
            authorization = await capture.requestAuthorization()
            if authorization == .authorized { beginCaptureIfReady() }
        }
        .accessibilityIdentifier("standalone.scanner.requesting")
    }

    private func resolveCapture() -> any QRCodeCapturing {
        if let injectedCapture { return injectedCapture }
        if let ownedCapture { return ownedCapture }
        let created = AVCaptureQRCodeScanner()
        ownedCapture = created
        return created
    }

    private func beginCaptureIfReady() {
        guard authorization == .authorized, scenePhase != .background else { return }
        let capture = resolveCapture()
        syncPreviewLayer(from: capture)
        guard !isCaptureActive else { return }
        isCaptureActive = true
        capture.begin { payload in
            guard authorization == .authorized, !isRecognitionPaused else { return }
            switch recognizer.accept(payload) {
            case .accepted(let url):
                playAcceptFeedback()
                onPairingLink(url)
            case .ignored, .duplicate:
                break
            }
        }
        syncPreviewLayer(from: capture)
    }

    /// A light impact confirms that the camera read a pairing link, matching the
    /// tactile feedback of a native scan surface. The flow itself then shows its
    /// connecting state, so this is the only scan-time feedback.
    private func playAcceptFeedback() {
        #if canImport(UIKit)
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        #endif
    }

    private func refreshAuthorization() {
        let current = (injectedCapture ?? ownedCapture)?.authorization
            ?? AVCaptureQRCodeScanner.currentAuthorization
        if authorization != current { authorization = current }
        if current != .authorized { stopCapture() }
    }

    private func stopCapture() {
        guard let capture = injectedCapture ?? ownedCapture else { return }
        capture.end()
        isCaptureActive = false
        syncPreviewLayer(from: capture)
    }

    private func syncPreviewLayer(from capture: any QRCodeCapturing) {
        if previewLayer !== capture.previewLayer {
            previewLayer = capture.previewLayer
        }
    }
}
