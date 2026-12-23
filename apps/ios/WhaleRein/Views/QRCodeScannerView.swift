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
    var onPairingLink: (URL) -> Void
    var onRequestManualEntry: () -> Void

    @State private var capture: any QRCodeCapturing
    @State private var authorization: QRCameraAuthorization
    @State private var recognizer = QRPayloadRecognizer()
    @State private var invalidPayloadKey: L10nKey?
    @State private var isScanning = false

    @MainActor
    init(
        capture: (any QRCodeCapturing)? = nil,
        onPairingLink: @escaping (URL) -> Void,
        onRequestManualEntry: @escaping () -> Void
    ) {
        let resolved = capture ?? AVCaptureQRCodeScanner()
        _capture = State(initialValue: resolved)
        _authorization = State(initialValue: resolved.authorization)
        self.onPairingLink = onPairingLink
        self.onRequestManualEntry = onRequestManualEntry
    }

    var body: some View {
        Group {
            switch authorization {
            case .authorized:
                scanner
            case .notDetermined:
                requesting
            case .denied, .restricted:
                denied
            case .unavailable:
                unavailable
            }
        }
        .onDisappear {
            capture.end()
            isScanning = false
        }
    }

    private var scanner: some View {
        ZStack {
            CameraPreviewLayerView(layer: capture.previewLayer)
                .clipShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
            ScannerReticle()
            VStack(spacing: 8) {
                Text(L10n.standalonePairingScanTitle.key)
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.white)
                Text(L10n.standalonePairingScanHint.key)
                    .font(.footnote)
                    .foregroundStyle(.white.opacity(0.8))
                    .multilineTextAlignment(.center)
            }
            .padding(16)
            .background(.black.opacity(0.35), in: RoundedRectangle(cornerRadius: 14))
            .padding(20)
            .frame(maxHeight: .infinity, alignment: .bottom)
            if let invalidPayloadKey {
                Label {
                    Text(invalidPayloadKey.key)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .font(.footnote)
                .foregroundStyle(.white)
                .padding(10)
                .background(.red.opacity(0.85), in: RoundedRectangle(cornerRadius: 12))
                .padding(16)
                .frame(maxHeight: .infinity, alignment: .top)
                .accessibilityIdentifier("standalone.scanner.error")
            }
        }
        .aspectRatio(3.0 / 4.0, contentMode: .fit)
        .background(Color.black)
        .onAppear(perform: beginScanning)
        .accessibilityIdentifier("standalone.scanner")
    }

    private var requesting: some View {
        VStack(spacing: 12) {
            ProgressView()
            Text(L10n.standalonePairingScanHint.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding(24)
        .task {
            authorization = await capture.requestAuthorization()
            if authorization == .authorized { beginScanning() }
        }
        .accessibilityIdentifier("standalone.scanner.requesting")
    }

    private var denied: some View {
        ScannerFallbackCard(
            title: L10n.standalonePairingCameraDeniedTitle,
            message: L10n.standalonePairingCameraDeniedBody,
            identifier: "standalone.scanner.denied",
            primaryTitle: L10n.standalonePairingOpenSettings,
            primaryAction: openSettings,
            secondaryTitle: L10n.standalonePairingUsePaste,
            secondaryAction: onRequestManualEntry
        )
    }

    private var unavailable: some View {
        ScannerFallbackCard(
            title: L10n.standalonePairingCameraDeniedTitle,
            message: L10n.standalonePairingCameraUnavailable,
            identifier: "standalone.scanner.unavailable",
            primaryTitle: L10n.standalonePairingUsePaste,
            primaryAction: onRequestManualEntry,
            secondaryTitle: nil,
            secondaryAction: nil
        )
    }

    private func beginScanning() {
        guard authorization == .authorized, !isScanning else { return }
        isScanning = true
        capture.begin { payload in
            guard authorization == .authorized else { return }
            switch recognizer.accept(payload) {
            case .accepted(let url):
                capture.end()
                isScanning = false
                onPairingLink(url)
            case .invalid(let error):
                invalidPayloadKey = L10nKey.invitationErrorKey(for: error)
            case .ignored, .duplicate:
                break
            }
        }
    }

    private func openSettings() {
        #if canImport(UIKit)
        guard let url = URL(string: UIApplication.openSettingsURLString) else { return }
        UIApplication.shared.open(url)
        #else
        onRequestManualEntry()
        #endif
    }
}

private struct ScannerFallbackCard: View {
    let title: L10nKey
    let message: L10nKey
    let identifier: String
    let primaryTitle: L10nKey
    let primaryAction: () -> Void
    let secondaryTitle: L10nKey?
    let secondaryAction: (() -> Void)?

    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "camera.viewfinder")
                .font(.system(size: 34, weight: .light))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(title.key)
                .font(.headline)
                .multilineTextAlignment(.center)
            Text(message.key)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            VStack(spacing: 10) {
                Button(primaryTitle.key, action: primaryAction)
                    .glassButtonStyle(prominent: true)
                    .controlSize(.large)
                    .frame(maxWidth: .infinity)
                    .accessibilityIdentifier("\(identifier).primary")
                if let secondaryTitle, let secondaryAction {
                    Button(secondaryTitle.key, action: secondaryAction)
                        .glassButtonStyle()
                        .controlSize(.large)
                        .frame(maxWidth: .infinity)
                        .accessibilityIdentifier("\(identifier).secondary")
                }
            }
            .padding(.top, 4)
        }
        .padding(24)
        .frame(maxWidth: .infinity)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 20))
        .accessibilityIdentifier(identifier)
    }
}

private struct ScannerReticle: View {
    var body: some View {
        RoundedRectangle(cornerRadius: 18, style: .continuous)
            .strokeBorder(.white.opacity(0.85), style: StrokeStyle(lineWidth: 3, dash: [28, 14]))
            .padding(48)
            .accessibilityHidden(true)
    }
}

private struct CameraPreviewLayerView: UIViewRepresentable {
    let layer: AVCaptureVideoPreviewLayer?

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
    private weak var preview: AVCaptureVideoPreviewLayer?

    func attach(_ layer: AVCaptureVideoPreviewLayer?) {
        guard preview !== layer else {
            preview?.frame = bounds
            return
        }
        preview?.removeFromSuperlayer()
        preview = layer
        guard let layer else { return }
        layer.videoGravity = .resizeAspectFill
        layer.frame = bounds
        self.layer.addSublayer(layer)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        preview?.frame = bounds
    }
}
