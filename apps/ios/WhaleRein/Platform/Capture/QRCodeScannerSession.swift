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

/// Low-level capture session driver owned by `QRCaptureSessionCoordinator` on
/// its serial queue. Separating the AVFoundation calls behind this seam lets
/// unit tests verify idempotent start/stop, rapid `begin -> end -> begin`
/// ordering, and interruption/error recovery without camera hardware.
protocol QRCaptureSessionDriving: AnyObject, Sendable {
    var isRunning: Bool { get }
    func configure() -> Bool
    func startRunning()
    func stopRunning()
}

/// Serial-queue state machine for a single reusable capture session. All
/// methods must be called on the owning serial queue so configuration,
/// start/stop, and error recovery execute strictly in FIFO order.
final class QRCaptureSessionCoordinator: @unchecked Sendable {
    private let driver: any QRCaptureSessionDriving
    private(set) var isConfigured = false
    private(set) var shouldRun = false

    init(driver: any QRCaptureSessionDriving) {
        self.driver = driver
    }

    func begin() {
        shouldRun = true
        if !isConfigured {
            guard driver.configure() else { return }
            isConfigured = true
        }
        if !driver.isRunning {
            driver.startRunning()
        }
    }

    func end() {
        shouldRun = false
        if driver.isRunning {
            driver.stopRunning()
        }
    }

    func recoverIfNeeded() {
        guard shouldRun, isConfigured, !driver.isRunning else { return }
        driver.startRunning()
    }
}

/// AVFoundation-backed implementation. Owns one reusable `AVCaptureSession` and
/// one permanently bound `AVCaptureVideoPreviewLayer` for its lifetime so
/// pausing/resuming never tears down or swaps the preview layer. All session
/// mutations serialize on `sessionQueue`, and only payload delivery hops back
/// to the main actor.
@MainActor
final class AVCaptureQRCodeScanner: QRCodeCapturing {
    private let sessionQueue = DispatchQueue(label: "com.whalerein.ios.qr-capture")
    private let metadataQueue = DispatchQueue(label: "com.whalerein.ios.qr-metadata")
    private let session: AVCaptureSession
    private let preview: AVCaptureVideoPreviewLayer
    private let coordinator: QRCaptureSessionCoordinator
    private let delegate: MetadataDelegate
    private var onPayload: (@MainActor (String) -> Void)?
    private var notificationObservers: [NSObjectProtocol] = []

    private static var hasCameraDevice: Bool {
        AVCaptureDevice.default(for: .video) != nil
    }

    /// Pure authorization probe that does not allocate an `AVCaptureSession` or
    /// dispatch queue. Views call this during initialization instead of
    /// constructing a throwaway scanner.
    static var currentAuthorization: QRCameraAuthorization {
        guard hasCameraDevice else { return .unavailable }
        return QRCameraAuthorization(AVCaptureDevice.authorizationStatus(for: .video))
    }

    init() {
        let session = AVCaptureSession()
        let preview = AVCaptureVideoPreviewLayer(session: session)
        // The viewfinder should fill the rounded frame. Set here because the
        // scanner view hosts a plain `CALayer` and must not downcast (the
        // architecture gate forbids `as?` in views).
        preview.videoGravity = .resizeAspectFill
        let delegate = MetadataDelegate()
        let driver = AVFoundationCaptureDriver(
            session: session,
            delegate: delegate,
            metadataQueue: metadataQueue
        )
        let coordinator = QRCaptureSessionCoordinator(driver: driver)
        self.session = session
        self.preview = preview
        self.delegate = delegate
        self.coordinator = coordinator
        delegate.onCode = { [weak self] value in
            self?.onPayload?(value)
        }
        installSessionObservers()
    }

    deinit {
        for observer in notificationObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        let coordinator = self.coordinator
        sessionQueue.async {
            coordinator.end()
        }
    }

    var authorization: QRCameraAuthorization {
        Self.currentAuthorization
    }

    var previewLayer: CALayer? { preview }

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
        self.onPayload = onPayload
        let coordinator = self.coordinator
        sessionQueue.async {
            coordinator.begin()
        }
    }

    func end() {
        onPayload = nil
        let coordinator = self.coordinator
        sessionQueue.async {
            coordinator.end()
        }
    }

    private func installSessionObservers() {
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            AVCaptureSession.runtimeErrorNotification,
            AVCaptureSession.interruptionEndedNotification,
        ]
        let queue = sessionQueue
        let coordinator = self.coordinator
        notificationObservers = names.map { name in
            center.addObserver(forName: name, object: session, queue: nil) { _ in
                queue.async {
                    coordinator.recoverIfNeeded()
                }
            }
        }
    }

    private final class AVFoundationCaptureDriver: QRCaptureSessionDriving, @unchecked Sendable {
        private let session: AVCaptureSession
        private let delegate: MetadataDelegate
        private let metadataQueue: DispatchQueue

        init(
            session: AVCaptureSession,
            delegate: MetadataDelegate,
            metadataQueue: DispatchQueue
        ) {
            self.session = session
            self.delegate = delegate
            self.metadataQueue = metadataQueue
        }

        var isRunning: Bool {
            session.isRunning
        }

        func configure() -> Bool {
            session.beginConfiguration()
            defer { session.commitConfiguration() }
            session.sessionPreset = .high
            guard let device = AVCaptureDevice.default(for: .video),
                  let input = try? AVCaptureDeviceInput(device: device),
                  session.canAddInput(input) else {
                return false
            }
            session.addInput(input)
            let output = AVCaptureMetadataOutput()
            guard session.canAddOutput(output) else { return false }
            session.addOutput(output)
            output.setMetadataObjectsDelegate(delegate, queue: metadataQueue)
            guard output.availableMetadataObjectTypes.contains(.qr) else { return false }
            output.metadataObjectTypes = [.qr]
            return true
        }

        func startRunning() {
            session.startRunning()
        }

        func stopRunning() {
            session.stopRunning()
        }
    }

    private final class MetadataDelegate: NSObject, AVCaptureMetadataOutputObjectsDelegate, @unchecked Sendable {
        var onCode: (@MainActor @Sendable (String) -> Void)?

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
                let handler = onCode
                Task { @MainActor in handler?(value) }
                return
            }
        }
    }
}
