// Camera QR scanning behind an injectable seam.
//
// `QRCodeScannerView` renders either the live preview or an in-place fallback,
// so the pairing flow never dead-ends when the camera is denied. The session
// wrapper keeps AVFoundation off the main actor, and the pure
// `QRPayloadRecognizer` owns validation and duplicate-payload debouncing so the
// logic is testable on a Simulator without camera hardware.

import AVFoundation
import Foundation
import QuartzCore

enum QRCameraAuthorization: Equatable, Sendable {
    case notDetermined
    case authorized
    case denied
    case restricted
    /// The device has no usable camera (for example the Simulator).
    case unavailable

    init(_ status: AVAuthorizationStatus) {
        switch status {
        case .authorized:
            self = .authorized
        case .denied:
            self = .denied
        case .restricted:
            self = .restricted
        case .notDetermined:
            self = .notDetermined
        @unknown default:
            self = .restricted
        }
    }
}

/// One QR payload recognised by the live scanner.
enum QRRecognition: Equatable, Sendable {
    case accepted(URL)
    case ignored
    case duplicate
    case invalid(InvitationParseError)
}

/// Pure recognition policy: accept only `whalerein://pair` payloads, parse them
/// through `InvitationParser`, and drop a repeat of the same payload for a short
/// window so one QR code held in frame starts a single pairing attempt.
struct QRPayloadRecognizer: Equatable, Sendable {
    private(set) var lastAcceptedPayload: String?
    private(set) var lastAcceptedAt: Date?
    let debounce: TimeInterval

    init(debounce: TimeInterval = 2.0) {
        self.debounce = debounce
    }

    mutating func accept(_ payload: String, now: Date = Date()) -> QRRecognition {
        let raw = payload.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty, let url = URL(string: raw), InvitationParser.isPairingRoute(url) else {
            return .ignored
        }
        if let last = lastAcceptedPayload,
           last == raw,
           let at = lastAcceptedAt,
           now.timeIntervalSince(at) < debounce {
            return .duplicate
        }
        switch InvitationParser.parse(raw, now: now) {
        case .failure(let error):
            return .invalid(error)
        case .success:
            lastAcceptedPayload = raw
            lastAcceptedAt = now
            return .accepted(url)
        }
    }
}

/// Camera seam consumed by `QRCodeScannerView`. Views only send start/stop
/// intents and render the preview layer; the concrete session is injected, so
/// tests can substitute a fake without camera hardware.
@MainActor
protocol QRCodeCapturing: AnyObject {
    var authorization: QRCameraAuthorization { get }
    /// Preview layer for the live viewfinder, if the capture session is ready.
    ///
    /// Typed `CALayer` rather than `AVCaptureVideoPreviewLayer` so a fake
    /// capture can host a stand-in frame (the Simulator has no camera). That is
    /// presentation-neutral for the production scanner: the view hosts any
    /// layer, and the AVFoundation subclass configures its own fill mode when
    /// it creates the layer.
    var previewLayer: CALayer? { get }
    func requestAuthorization() async -> QRCameraAuthorization
    func begin(onPayload: @escaping @MainActor (String) -> Void)
    func end()
}

/// AVFoundation-backed implementation. All session mutation happens on a
/// private serial queue; only the payload callback hops to the main actor.
@MainActor
final class AVCaptureQRCodeScanner: QRCodeCapturing {
    private let sessionQueue = DispatchQueue(label: "com.whalerein.ios.qr-capture")
    private var session: AVCaptureSession?
    private var output: AVCaptureMetadataOutput?
    private var delegate: MetadataDelegate?
    private var layer: AVCaptureVideoPreviewLayer?

    private static var hasCameraDevice: Bool {
        AVCaptureDevice.default(for: .video) != nil
    }

    var authorization: QRCameraAuthorization {
        guard Self.hasCameraDevice else { return .unavailable }
        return QRCameraAuthorization(AVCaptureDevice.authorizationStatus(for: .video))
    }

    var previewLayer: CALayer? { layer }

    func requestAuthorization() async -> QRCameraAuthorization {
        guard Self.hasCameraDevice else { return .unavailable }
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .notDetermined:
            _ = await AVCaptureDevice.requestAccess(for: .video)
            return authorization
        case .authorized:
            return .authorized
        case .denied:
            return .denied
        case .restricted:
            return .restricted
        @unknown default:
            return .restricted
        }
    }

    func begin(onPayload: @escaping @MainActor (String) -> Void) {
        guard authorization == .authorized else { return }
        let delegate = MetadataDelegate(onPayload: onPayload)
        self.delegate = delegate
        let layer = AVCaptureVideoPreviewLayer()
        // The viewfinder should fill the rounded frame. Set here because the
        // scanner view hosts a plain `CALayer` and must not downcast (the
        // architecture gate forbids `as?` in views).
        layer.videoGravity = .resizeAspectFill
        self.layer = layer
        sessionQueue.async { [weak self] in
            guard let self else { return }
            let session = AVCaptureSession()
            session.sessionPreset = .high
            guard let device = AVCaptureDevice.default(for: .video),
                  let input = try? AVCaptureDeviceInput(device: device),
                  session.canAddInput(input) else {
                return
            }
            session.addInput(input)
            let output = AVCaptureMetadataOutput()
            guard session.canAddOutput(output) else { return }
            session.addOutput(output)
            let queue = DispatchQueue(label: "com.whalerein.ios.qr-metadata")
            output.setMetadataObjectsDelegate(delegate, queue: queue)
            output.metadataObjectTypes = [.qr]
            session.startRunning()
            Task { @MainActor [weak self] in
                guard let self, self.layer === layer else {
                    self?.sessionQueue.async {
                        if session.isRunning { session.stopRunning() }
                    }
                    return
                }
                self.session = session
                self.output = output
                layer.session = session
            }
        }
    }

    func end() {
        let session = self.session
        self.session = nil
        output = nil
        layer?.session = nil
        layer = nil
        delegate = nil
        guard let session else { return }
        sessionQueue.async {
            if session.isRunning { session.stopRunning() }
        }
    }

    private final class MetadataDelegate: NSObject, AVCaptureMetadataOutputObjectsDelegate {
        private let onPayload: @MainActor @Sendable (String) -> Void

        init(onPayload: @escaping @MainActor @Sendable (String) -> Void) {
            self.onPayload = onPayload
        }

        func metadataOutput(
            _ output: AVCaptureMetadataOutput,
            didOutput metadataObjects: [AVMetadataObject],
            from connection: AVCaptureConnection
        ) {
            for object in metadataObjects {
                guard let code = object as? AVMetadataMachineReadableCodeObject,
                      code.type == .qr,
                      let value = code.stringValue else { continue }
                // The delegate runs on the metadata queue; recognition and the
                // flow model are main-actor isolated.
                Task { @MainActor in onPayload(value) }
                return
            }
        }
    }
}
