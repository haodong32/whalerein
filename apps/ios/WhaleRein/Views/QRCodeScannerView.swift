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
    var onPairingLink: (URL) -> Void
    var onRequestManualEntry: () -> Void
    var onAuthorizationChange: ((QRCameraAuthorization) -> Void)? = nil

    @Environment(\.scenePhase) private var scenePhase
    private let injectedCapture: (any QRCodeCapturing)?
    @State private var ownedCapture: (any QRCodeCapturing)?
    @State private var previewLayer: CALayer?
    @State private var authorization: QRCameraAuthorization
    @State private var recognizer = QRPayloadRecognizer()
    @State private var invalidPayloadKey: L10nKey?
    @State private var isCaptureActive = false
    /// Mirrors `isPaused` inside `@State` storage so the long-lived
    /// `capture.begin` callback reads the live pause state rather than the
    /// struct value captured when capture started.
    @State private var isRecognitionPaused: Bool

    @MainActor
    init(
        capture: (any QRCodeCapturing)? = nil,
        isPaused: Bool = false,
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

            if let invalidPayloadKey {
                Label {
                    Text(invalidPayloadKey.key)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .font(.footnote.weight(.medium))
                .foregroundStyle(.white)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(.red.opacity(0.9), in: Capsule())
                .padding(.top, 16)
                .frame(maxHeight: .infinity, alignment: .top)
                .accessibilityIdentifier("standalone.scanner.error")
            }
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
                onPairingLink(url)
            case .invalid(let error):
                invalidPayloadKey = L10nKey.invitationErrorKey(for: error)
            case .ignored, .duplicate:
                break
            }
        }
        syncPreviewLayer(from: capture)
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

private struct ScannerScrimOverlay: View {
    let cutoutSize: CGFloat
    let cornerRadius: CGFloat
    let verticalOffset: CGFloat

    var body: some View {
        ZStack {
            Color.black.opacity(0.48)
            RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                .frame(width: cutoutSize, height: cutoutSize)
                .offset(y: verticalOffset)
                .blendMode(.destinationOut)
        }
        .compositingGroup()
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

private struct ScannerReticle: View {
    var body: some View {
        ScannerCornerBrackets(length: 28, cornerRadius: 20)
            .stroke(.white, style: StrokeStyle(lineWidth: 4, lineCap: .round, lineJoin: .round))
            .shadow(color: .black.opacity(0.35), radius: 4, y: 1)
            .accessibilityHidden(true)
    }
}

private struct ScannerCornerBrackets: Shape {
    let length: CGFloat
    let cornerRadius: CGFloat

    func path(in rect: CGRect) -> Path {
        var path = Path()
        let r = min(cornerRadius, length)
        let l = length

        // Top-left
        path.move(to: CGPoint(x: rect.minX, y: rect.minY + l))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.minY + r))
        path.addQuadCurve(to: CGPoint(x: rect.minX + r, y: rect.minY), control: CGPoint(x: rect.minX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.minX + l, y: rect.minY))
        // Top-right
        path.move(to: CGPoint(x: rect.maxX - l, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX - r, y: rect.minY))
        path.addQuadCurve(to: CGPoint(x: rect.maxX, y: rect.minY + r), control: CGPoint(x: rect.maxX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.minY + l))
        // Bottom-right
        path.move(to: CGPoint(x: rect.maxX, y: rect.maxY - l))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.maxY - r))
        path.addQuadCurve(to: CGPoint(x: rect.maxX - r, y: rect.maxY), control: CGPoint(x: rect.maxX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.maxX - l, y: rect.maxY))
        // Bottom-left
        path.move(to: CGPoint(x: rect.minX + l, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX + r, y: rect.maxY))
        path.addQuadCurve(to: CGPoint(x: rect.minX, y: rect.maxY - r), control: CGPoint(x: rect.minX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.maxY - l))

        return path
    }
}

private struct CameraPreviewLayerView: UIViewRepresentable {
    let layer: CALayer?

    func makeUIView(context: Context) -> PreviewContainerView {
        let view = PreviewContainerView()
        view.backgroundColor = .black
        view.attach(layer)
        return view
    }

    func updateUIView(_ uiView: PreviewContainerView, context: Context) {
        uiView.attach(layer)
    }
}

private final class PreviewContainerView: UIView {
    private weak var preview: CALayer?

    func attach(_ layer: CALayer?) {
        guard preview !== layer else {
            preview?.frame = bounds
            return
        }
        preview?.removeFromSuperlayer()
        preview = layer
        guard let layer else { return }
        layer.frame = bounds
        self.layer.addSublayer(layer)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        preview?.frame = bounds
    }
}
