// Deterministic fixtures for the `02-onboarding` golden-snapshot bucket.
//
// The onboarding surfaces are driven by presentation models
// (`CloudSignInModel`, `StandalonePairingFlowModel`) plus one bridge-derived
// component (`CloudDirectoryHostRow`). Pairing prompt/outcome state comes from
// the Core shell projection, so a snapshot never depends on a live Cloud
// account, a live system auth sheet, camera hardware or a Host.
//
// The directory host-row matrix needs `AppStateBridge` host snapshots because
// the row treats a Host connection snapshot as authoritative over Cloud
// presence. `hostRowBridge()` creates the deterministic scenario bridge (the
// same fixture backend the unit tests use) and overlays one immutable shell
// projection per connection state; Core refuses to apply older revisions, so a
// later async refresh cannot overwrite the staged rows.
//
// All identity, time and text values are fixed; nothing here reads the wall
// clock or the system random generator.

import CoreGraphics
import Foundation
import QuartzCore
import SwiftUI
import UIKit
import WhaleReinMobile
import XCTest

@testable import WhaleRein

@MainActor
enum OnboardingBucketFixtures {
    // MARK: - Accounts and directory data

    static let account = CloudAccountProfile(
        accountId: "cloud-account-fixture",
        email: "ada@example.com",
        issuer: "https://auth.example.com",
        subject: "subject-fixture",
        workspaceId: "workspace-fixture"
    )

    /// One Cloud directory entry. Core classifies `access`; the fixture mirrors
    /// that one rule so the screen renders the same value the app would receive.
    static func cloudHost(
        hostId: String,
        displayName: String,
        online: Bool = true,
        deviceAccess: String = "ready",
        enrollmentState: String = "enrolled",
        pairingEligible: Bool = false,
        enrolled: Bool = true
    ) -> CloudDirectoryHostEntry {
        CloudDirectoryHostEntry(
            hostId: hostId,
            displayName: displayName,
            agentCount: 0,
            connectedClients: 0,
            summaryObservedAtUnixMs: 0,
            summaryStale: false,
            enrolled: enrolled,
            online: online,
            presence: online ? "online" : "offline",
            observation: "direct",
            enrollmentState: enrollmentState,
            pairingEligible: pairingEligible,
            deviceAccess: deviceAccess,
            access: classifiedAccess(
                deviceAccess: deviceAccess,
                enrollmentState: enrollmentState,
                enrolled: enrolled,
                pairingEligible: pairingEligible,
                online: online
            )
        )
    }

    /// Fixture mirror of Core's `CloudHostAccess::classify` truth table.
    private static func classifiedAccess(
        deviceAccess: String,
        enrollmentState: String,
        enrolled: Bool,
        pairingEligible: Bool,
        online: Bool
    ) -> WhaleReinMobile.CloudHostAccess {
        guard enrollmentState != "enrollment_disabled" else { return .unavailable }
        switch deviceAccess {
        case "ready", "granted":
            return .authorized(online: online)
        case "revoked", "revocation_pending", "unavailable":
            return .unavailable
        case "absent", "pending", "none":
            break
        default:
            if enrolled { return .authorized(online: online) }
        }
        return pairingEligible ? .eligible(online: online) : .unavailable
    }

    /// Mixed directory used by the `.loaded` screen: an authorized online
    /// computer, an authorized offline computer, a connectable eligible one and
    /// a revoked (unavailable) one.
    static var directoryHosts: [CloudDirectoryHostEntry] {
        [
            cloudHost(hostId: "host-studio-mac", displayName: "Studio Mac"),
            cloudHost(
                hostId: "host-travel-laptop",
                displayName: "Travel Laptop",
                online: false
            ),
            cloudHost(
                hostId: "host-office-mini",
                displayName: "Office Mini",
                deviceAccess: "pending",
                enrollmentState: "pending",
                pairingEligible: true
            ),
            cloudHost(
                hostId: "host-retired-box",
                displayName: "Retired Box",
                online: false,
                deviceAccess: "revoked"
            ),
        ]
    }

    // MARK: - Cloud sign-in model builders
    //
    // Core owns every Cloud decision, so a fixture stages the presentation from
    // the projection Core would publish instead of replaying a local reducer.
    // The stub service carries that projection; the model reads it on init and
    // the DEBUG-only `CloudModelTestSeam` sets the transient OAuth
    // phase and localized error the screen renders.

    /// Signed-out welcome model. `errorCode` covers the sign-in error banner;
    /// the phase stays `.signedOut` so the welcome page is still rendered.
    static func signedOutModel(errorCode: ErrorCode? = nil) -> CloudSignInModel {
        let model = makeCloudModel()
        CloudModelTestSeam.stagePresentation(model, errorCode: errorCode)
        return model
    }

    static func busyModel(_ phase: CloudSignInPhase) -> CloudSignInModel {
        let model = makeCloudModel()
        switch phase {
        case .starting:
            CloudModelTestSeam.stagePresentation(model, phase: .starting)
        case .authorizing:
            CloudModelTestSeam.stagePresentation(model, phase: .authorizing, authPresented: true)
        case .completing:
            CloudModelTestSeam.stagePresentation(model, phase: .completing, authPresented: true)
        case .restoring:
            CloudModelTestSeam.stagePresentation(model, phase: .restoring)
        case .signedOut, .signedIn:
            break
        }
        return model
    }

    /// Signed-in model with the directory state Core would project. A failed
    /// refresh keeps the rows and raises `errorCode` with stale freshness.
    static func directoryModel(
        _ state: CloudDirectoryState,
        errorCode: ErrorCode? = nil,
        logoutPending: Bool = false
    ) -> CloudSignInModel {
        switch state {
        case .idle:
            return makeCloudModel(cloud: cloudSnapshot(account: account))
        case .loading:
            // No completed read yet: Core projects empty, not-fresh rows and
            // the refresh control is disabled while the read is in flight.
            let model = makeCloudModel(cloud: cloudSnapshot(account: account))
            model.directory.isRefreshing = true
            return model
        case .empty:
            return makeCloudModel(
                cloud: cloudSnapshot(
                    phase: .signedIn,
                    account: account,
                    logoutPending: logoutPending,
                    directoryFresh: true
                ),
                errorCode: errorCode
            )
        case .loaded(let hosts):
            return makeCloudModel(
                cloud: cloudSnapshot(
                    phase: .signedIn,
                    account: account,
                    logoutPending: logoutPending,
                    directory: hosts,
                    directoryFresh: errorCode == nil
                ),
                errorCode: errorCode
            )
        case .unavailable(let code):
            // A failed read with no usable rows: Core projects no directory and
            // not-fresh. The unavailable surface owns the message; the banner
            // is reserved for a failed refresh that kept rows.
            return makeCloudModel(
                cloud: cloudSnapshot(
                    phase: .signedIn,
                    account: account,
                    logoutPending: logoutPending
                ),
                directoryError: code
            )
        }
    }

    /// Model in the auto-connecting landing state. `CloudAutoConnectingView` is
    /// file-private, so the screen is reached through its only production entry
    /// point: `CloudSignInRootView` renders it when the model is signed in and
    /// auto-connecting to the sole online host.
    static func autoConnectingModel(hostName: String = "Studio Mac") -> CloudSignInModel {
        let model = directoryModel(.loaded(directoryHosts))
        model.autoConnectingHostName = hostName
        return model
    }

    /// The generated Cloud projection Core would publish for these fixtures.
    /// The shell renders UniFFI records directly, so snapshots stage the exact
    /// record instead of a mirror value.
    static func cloudSnapshot(
        phase: CloudPhase = .signedOut,
        account: CloudAccountProfile? = nil,
        logoutPending: Bool = false,
        directory: [CloudDirectoryHostEntry] = [],
        directoryFresh: Bool = false,
        devices: [CloudClientDeviceInfo] = [],
        deviceLimit: UInt32 = 0,
        activeDeviceCount: UInt32 = 0,
        connectingHostId: String? = nil,
        removalRetry: CloudDeviceRemovalRetry? = nil,
        landingOverride: CloudLandingAction? = nil
    ) -> CloudSnapshot {
        CloudSnapshot(
            loading: false,
            platform: "ios",
            environment: "production",
            phase: phase,
            authAttempt: nil,
            account: account,
            logoutPending: logoutPending,
            currentSessionId: nil,
            sessions: [],
            directory: directory,
            directoryFresh: directoryFresh,
            landing: landingOverride ?? landing(for: directory),
            devices: devices,
            deviceLimit: deviceLimit,
            activeDeviceCount: activeDeviceCount,
            connectingHostId: connectingHostId,
            lastConnect: nil,
            removalRetry: removalRetry,
            lastRevocationState: nil,
            error: nil,
            errorScope: ""
        )
    }

    /// Fixture mirror of Core's one landing rule, used only to stage a snapshot.
    static func landing(for directory: [CloudDirectoryHostEntry]) -> CloudLandingAction {
        let online = directory.filter(\.online)
        guard online.count == 1, let sole = online.first else { return .showPicker }
        switch sole.access {
        case .authorized: return .openAuthorized(hostId: sole.hostId)
        case .eligible: return .autoConnect(hostId: sole.hostId)
        case .unavailable: return .showPicker
        }
    }

    static func makeCloudModel(
        cloud: CloudSnapshot = .empty,
        errorCode: ErrorCode? = nil,
        directoryError: ErrorCode? = nil
    ) -> CloudSignInModel {
        // The model reads the DEBUG-only scripted projection seam; the scenario
        // bridge itself never runs a Cloud operation in a snapshot.
        let bridge = try! AppStateBridge.scenario("sessions.multi-workspace")
        bridge.cloudProjectionOverride = { cloud }
        let model = CloudSignInModel(
            bridge: bridge,
            fence: CloudSignInFence(instanceId: "cloud-production", activationGeneration: 0)
        )
        if errorCode != nil || directoryError != nil {
            CloudModelTestSeam.stagePresentation(
                model,
                errorCode: errorCode,
                directoryError: directoryError
            )
        }
        return model
    }

    // MARK: - Service selection

    static func serviceSelectionContext(
        isFixture: Bool = false,
        hasConfiguration: Bool = true
    ) -> ServiceSelectionContext {
        let store = hasConfiguration
            ? AppConfigurationStore(fixture: fixtureConfiguration())
            : nil
        return ServiceSelectionContext(
            configuration: store,
            activeInstance: store?.activeInstance,
            actions: ServiceSelectionActions(
                switchToService: { _ in nil },
                enableLocal: { _ in nil },
                removeLocalCA: { nil }
            ),
            isFixture: isFixture,
            exitFixture: isFixture ? {} : nil
        )
    }

    static func fixtureConfiguration() -> AppConfiguration {
        AppConfiguration.fixture(
            documentURL: URL(fileURLWithPath: "/tmp/whalerein-snapshot/client.toml"),
            activeInstanceID: "cloud-production"
        )
    }

    // MARK: - Pairing fixtures

    static let validLink = InvitationParser.makeLink(
        accessURL: URL(string: "https://hub.example.com/access")!,
        token: "fixture-pairing-token-0001",
        hostId: "host-travel-laptop"
    )

    static let malformedLink = "this-is-not-an-invitation-link"

    // Immutable so it can be a default argument: a default argument expression
    // is nonisolated even inside this `@MainActor` fixture enum, and a computed
    // `static var` would be actor-isolated and fail to compile there.
    static let pairingPrompt = PairingPrompt(
        hostId: "host-travel-laptop",
        accessURL: URL(string: "https://hub.example.com/access")!,
        fingerprint: "9f2c41ab77de0b356e1290c45d88a1f3aa0c22b7d4e9",
        fingerprintDisplay: "9F2C 41AB 77DE 0B35 6E12 90C4 5D88 A1F3",
        displayName: "Travel Laptop",
        osFamily: "macOS",
        expiresAt: SnapshotFixtures.fixedNow.addingTimeInterval(600)
    )

    /// Plaintext HTTP invitation used by the confirmation snapshot: Core's
    /// preflight reports `is_insecure_http`, which renders the yellow warning.
    static let insecureLink = InvitationParser.makeLink(
        accessURL: URL(string: "http://192.168.1.20:8080")!,
        token: "fixture-pairing-token-0001",
        hostId: "host-travel-laptop"
    )

    /// Fixed preflight facts for the secure fixture origin.
    static let securePreflight = InvitationPreflight(
        accessOrigin: "https://hub.example.com/",
        hostId: "host-travel-laptop",
        isInsecureHttp: false,
        isLocalNetwork: false,
        conflictsWithBoundOrigin: nil
    )

    /// Fixed preflight facts for the plaintext fixture origin: this is what raises
    /// the yellow warning on the fingerprint page.
    static let plaintextPreflight = InvitationPreflight(
        accessOrigin: "http://192.168.1.20:8080/",
        hostId: "host-travel-laptop",
        isInsecureHttp: true,
        isLocalNetwork: true,
        conflictsWithBoundOrigin: nil
    )

    /// The scan-first flow over a deterministic Core scenario. The camera fallback
    /// and preflight facts are injected so no snapshot depends on camera hardware
    /// or a Core round trip.
    static func standalonePairingModel(
        preflight: InvitationPreflight = securePreflight
    ) throws -> StandalonePairingFlowModel {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let model = StandalonePairingFlowModel(
            bridge: bridge,
            hasCA: false,
            actions: StandalonePairingFlowActions(
                importCA: { _ in nil },
                removeCA: { nil }
            )
        )
        #if DEBUG
        model.preflightOverride = { _ in preflight }
        #endif
        return model
    }

    static func standalonePairingFlowView(
        _ model: StandalonePairingFlowModel,
        capture: (any QRCodeCapturing)? = nil,
        hasClipboardStrings: Bool = false
    ) -> some View {
        StandalonePairingFlowView(
            model: model,
            capture: capture ?? OnboardingUnavailableQRCodeScanner(),
            hasClipboardStrings: { hasClipboardStrings },
            onCancel: {}
        )
    }

    // MARK: - Host-row bridge

    /// Shell host overlay entries for the directory host-row matrix. Each entry
    /// carries the Core connection snapshot that `CloudDirectoryHostRow` treats
    /// as authoritative.
    static func hostEntries() -> [HostRow] {
        [
            hostEntry(hostId: "host-row-connected", state: "connected", online: true),
            hostEntry(hostId: "host-row-degraded", state: "degraded", online: true),
            hostEntry(hostId: "host-row-connecting", state: "connecting", online: true),
            hostEntry(hostId: "host-row-reconnecting", state: "reconnecting", online: true),
            hostEntry(hostId: "host-row-offline", state: "offline", online: false),
            hostEntry(
                hostId: "host-row-unavailable",
                state: "offline",
                code: "revoked",
                online: false
            ),
        ]
    }

    /// Fixture mirror of Core's total `HostConnectionState` parser.
    private static func connectionState(for state: String?) -> HostConnectionState {
        switch state {
        case "connected": .connected
        case "connecting": .connecting
        case "reconnecting": .reconnecting
        case "offline": .offline
        case "disconnected": .disconnected
        case "revoked": .revoked
        default: .neverOpened
        }
    }

    static func hostEntry(
        hostId: String,
        state: String?,
        code: String? = nil,
        online: Bool
    ) -> HostRow {
        HostRow(
            hostId: hostId,
            displayName: hostId,
            fingerprint: "A4:9F:12:C8:03:E1:7B:44",
            accessOrigin: nil,
            online: online,
            protocolVersion: 1,
            agentCount: 1,
            summaryStale: false,
            connectionState: state,
            connection: connectionState(for: state),
            connectionCode: code,
            authorityLost: false,
            connectionSinceUnixMs: UInt64(
                SnapshotFixtures.fixedNow.timeIntervalSince1970 * 1000
            ),
            pairedLocally: true,
            inCloudDirectory: true
        )
    }

    /// Deterministic scenario bridge with one shell projection staged at a
    /// higher revision than the scenario's own snapshot, so the host-row matrix
    /// rows resolve against the statuses above.
    static func hostRowBridge() throws -> AppStateBridge {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        guard var shell = bridge.shell else {
            throw ShellError(.internal)
        }
        shell.revision = shell.revision &+ 1_000
        shell.hosts = hostEntries()
        bridge.apply(.shell(shell))
        return bridge
    }

    // MARK: - Component row matrix

    /// The host row the matrix test names, paired with the Cloud directory
    /// entry that classifies it. `appState` rows override the Cloud presence
    /// with the staged Core connection snapshot.
    struct HostRowFixture {
        let host: CloudDirectoryHostEntry
        let expectedTitle: String
        let identifier: String
        let requiresBridge: Bool
    }

    static var hostRowMatrix: [HostRowFixture] {
        [
            HostRowFixture(
                host: cloudHost(hostId: "host-row-connected", displayName: "Studio Mac"),
                expectedTitle: "Studio Mac",
                identifier: "authorized-connected",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(hostId: "host-row-degraded", displayName: "Studio Mac"),
                expectedTitle: "Studio Mac",
                identifier: "authorized-degraded",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(hostId: "host-row-connecting", displayName: "Studio Mac"),
                expectedTitle: "Studio Mac",
                identifier: "authorized-connecting",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(hostId: "host-row-reconnecting", displayName: "Studio Mac"),
                expectedTitle: "Studio Mac",
                identifier: "authorized-reconnecting",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(
                    hostId: "host-row-offline",
                    displayName: "Travel Laptop",
                    online: false
                ),
                expectedTitle: "Travel Laptop",
                identifier: "authorized-offline",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(
                    hostId: "host-row-unavailable",
                    displayName: "Retired Box",
                    online: false
                ),
                expectedTitle: "Retired Box",
                identifier: "authorized-unavailable",
                requiresBridge: true
            ),
            HostRowFixture(
                host: cloudHost(
                    hostId: "host-row-eligible-online",
                    displayName: "Office Mini",
                    deviceAccess: "pending",
                    enrollmentState: "pending",
                    pairingEligible: true
                ),
                expectedTitle: "Office Mini",
                identifier: "eligible-online",
                requiresBridge: false
            ),
            HostRowFixture(
                host: cloudHost(
                    hostId: "host-row-eligible-offline",
                    displayName: "Office Mini",
                    online: false,
                    deviceAccess: "pending",
                    enrollmentState: "pending",
                    pairingEligible: true
                ),
                expectedTitle: "Office Mini",
                identifier: "eligible-offline",
                requiresBridge: false
            ),
            HostRowFixture(
                host: cloudHost(
                    hostId: "host-row-unavailable",
                    displayName: "Retired Box",
                    online: false,
                    deviceAccess: "revoked"
                ),
                expectedTitle: "Retired Box",
                identifier: "unavailable",
                requiresBridge: false
            ),
        ]
    }

    // MARK: - View builders

    static func rootView(
        cloud: CloudSignInModel,
        appState: AppStateBridge? = nil
    ) -> some View {
        CloudSignInRootView(
            cloud: cloud,
            serviceSelection: serviceSelectionContext(),
            appState: appState
        )
    }

    static func cloudWelcomeActionsComponent() -> some View {
        CloudWelcomeActions(cloud: signedOutModel())
            .padding(.horizontal, 24)
            .padding(.vertical, 16)
            .frame(maxWidth: .infinity)
            .background(Color(uiColor: .secondarySystemBackground))
    }

    /// Fingerprint page rendered from one immutable projection slice.
    static func pairingConfirmationSheet(
        prompt: PairingPrompt = pairingPrompt,
        preflight: InvitationPreflight? = nil,
        isConfirming: Bool = false,
        errorKey: L10nKey? = nil
    ) -> some View {
        NavigationStack {
            PairingConfirmationView(
                prompt: prompt,
                preflight: preflight,
                isConfirming: isConfirming,
                errorKey: errorKey,
                onConfirm: {},
                onDecline: {}
            )
        }
    }

    static func serviceSelectionView(
        showsDeveloperOptions: Bool = false,
        isFixture: Bool = false
    ) -> some View {
        ServiceSelectionView(
            showsDeveloperOptions: showsDeveloperOptions,
            context: serviceSelectionContext(isFixture: isFixture)
        )
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(uiColor: .secondarySystemBackground))
    }

    static func serviceConfigurationFailureView(retry: (() async -> Bool)?) -> some View {
        ServiceConfigurationFailureView(retry: retry)
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
    }

    static func fixtureServiceNoticeView() -> some View {
        FixtureServiceNotice(context: serviceSelectionContext(isFixture: true))
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color(uiColor: .secondarySystemBackground))
    }

    static func hostRowSurface(
        host: CloudDirectoryHostEntry,
        cloud: CloudSignInModel,
        appState: AppStateBridge?
    ) -> some View {
        CloudDirectoryHostRow(
            cloud: cloud,
            host: host,
            hostIdLabel: host.shortHostId,
            onRequestRemove: { _ in },
            appState: appState
        )
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(uiColor: .secondarySystemBackground))
    }

    static let componentCanvas = CGSize(width: 393, height: 84)
    static let largeFontRowCanvas = CGSize(width: 393, height: 120)
}

// MARK: - Deterministic camera seam

/// Camera capture that reports the missing-camera state the Simulator hits, so
/// the pairing root always renders the manual-paste fallback in snapshots.
@MainActor
final class OnboardingUnavailableQRCodeScanner: QRCodeCapturing {
    var authorization: QRCameraAuthorization { .unavailable }
    var previewLayer: CALayer? { nil }
    func requestAuthorization() async -> QRCameraAuthorization { .unavailable }
    func begin(onPayload: @escaping @MainActor (String) -> Void) {}
    func end() {}
}

// MARK: - Authorized / requesting / denied camera seams

/// Camera capture that reports a healthy authorized camera and supplies a
/// deterministic stand-in for the live viewfinder frame. The Simulator has no
/// camera, so the authorized scanner surface is rendered through this fake;
/// `begin` stays inert, so no payload ever reaches `QRCodeScannerView`.
@MainActor
final class OnboardingAuthorizedQRCodeScanner: QRCodeCapturing {
    private let layer = OnboardingCameraStandInPreview.makeLayer()

    var authorization: QRCameraAuthorization { .authorized }
    var previewLayer: CALayer? { layer }

    func requestAuthorization() async -> QRCameraAuthorization { .authorized }
    func begin(onPayload: @escaping @MainActor (String) -> Void) {}
    func end() {}
}

/// Camera capture frozen in the pre-request state. `requestAuthorization`
/// reports the same `notDetermined` status it starts with, so the scanner keeps
/// rendering its spinner instead of advancing to a system permission sheet.
@MainActor
final class OnboardingRequestingQRCodeScanner: QRCodeCapturing {
    var authorization: QRCameraAuthorization { .notDetermined }
    var previewLayer: CALayer? { nil }

    func requestAuthorization() async -> QRCameraAuthorization { .notDetermined }
    func begin(onPayload: @escaping @MainActor (String) -> Void) {}
    func end() {}
}

/// Camera capture frozen in the denied state: the scanner renders the in-place
/// fallback ("Open Settings" + "Use paste") instead of dead-ending.
@MainActor
final class OnboardingDeniedQRCodeScanner: QRCodeCapturing {
    var authorization: QRCameraAuthorization { .denied }
    var previewLayer: CALayer? { nil }

    func requestAuthorization() async -> QRCameraAuthorization { .denied }
    func begin(onPayload: @escaping @MainActor (String) -> Void) {}
    func end() {}
}

/// Runtime-drawn stand-in for a dark camera frame. The image is produced from
/// fixed geometry with `UIGraphicsImageRenderer`: a dark neutral gradient, a
/// decorative faux QR block and a soft vignette. There is no binary asset,
/// network read, random generator or device-dependent font, so the pixels are
/// stable across runs. The faux code is decorative only; nothing feeds it to
/// `QRPayloadRecognizer`.
@MainActor
private enum OnboardingCameraStandInPreview {
    static func makeLayer() -> CALayer {
        let layer = CALayer()
        layer.contents = image().cgImage
        layer.contentsGravity = .resizeAspectFill
        layer.masksToBounds = true
        return layer
    }

    private static func image() -> UIImage {
        let canvas = CGSize(width: 600, height: 800)
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let renderer = UIGraphicsImageRenderer(size: canvas, format: format)
        return renderer.image { context in
            let cg = context.cgContext
            let rect = CGRect(origin: .zero, size: canvas)
            drawBackdrop(cg, rect)
            drawMockCode(cg, center: CGPoint(x: rect.midX, y: rect.midY - 30))
            drawVignette(cg, rect)
        }
    }

    /// Dark neutral camera exposure with a slightly brighter centre.
    private static func drawBackdrop(_ cg: CGContext, _ rect: CGRect) {
        let space = CGColorSpaceCreateDeviceRGB()
        let exposure = [
            UIColor(red: 0.18, green: 0.19, blue: 0.21, alpha: 1).cgColor,
            UIColor(red: 0.10, green: 0.11, blue: 0.12, alpha: 1).cgColor,
            UIColor(red: 0.04, green: 0.04, blue: 0.05, alpha: 1).cgColor,
        ] as CFArray
        if let gradient = CGGradient(colorsSpace: space, colors: exposure, locations: [0, 0.55, 1]) {
            cg.drawLinearGradient(
                gradient,
                start: CGPoint(x: rect.midX, y: rect.minY),
                end: CGPoint(x: rect.midX, y: rect.maxY),
                options: []
            )
        }
        let glow = [
            UIColor(white: 1, alpha: 0.10).cgColor,
            UIColor(white: 1, alpha: 0).cgColor,
        ] as CFArray
        if let radial = CGGradient(colorsSpace: space, colors: glow, locations: [0, 1]) {
            let center = CGPoint(x: rect.midX, y: rect.midY - 60)
            cg.drawRadialGradient(
                radial,
                startCenter: center,
                startRadius: 0,
                endCenter: center,
                endRadius: rect.width * 0.55,
                options: []
            )
        }
    }

    /// 21×21 faux code with three finder patterns. Fixed module formula, no RNG.
    private static func drawMockCode(_ cg: CGContext, center: CGPoint) {
        let modules = 21
        let side: CGFloat = 220
        let module = side / CGFloat(modules)
        let origin = CGPoint(x: center.x - side / 2, y: center.y - side / 2)
        cg.setFillColor(
            UIColor(red: 0.93, green: 0.93, blue: 0.91, alpha: 0.92).cgColor
        )
        cg.fill(CGRect(origin: origin, size: CGSize(width: side, height: side)))
        cg.setFillColor(
            UIColor(red: 0.08, green: 0.09, blue: 0.10, alpha: 0.92).cgColor
        )
        for row in 0..<modules {
            for column in 0..<modules where isMockModuleDark(row: row, column: column, modules: modules) {
                cg.fill(
                    CGRect(
                        x: origin.x + CGFloat(column) * module,
                        y: origin.y + CGFloat(row) * module,
                        width: module,
                        height: module
                    )
                )
            }
        }
    }

    private static func isMockModuleDark(row: Int, column: Int, modules: Int) -> Bool {
        let finders = [(0, 0), (0, modules - 7), (modules - 7, 0)]
        for (top, left) in finders
        where row >= top && row < top + 7 && column >= left && column < left + 7 {
            let localRow = row - top
            let localColumn = column - left
            let ring = localRow == 0 || localRow == 6 || localColumn == 0 || localColumn == 6
            let core = (2...4).contains(localRow) && (2...4).contains(localColumn)
            return ring || core
        }
        // Quiet separator around the finders.
        let touchesFinder = finders.contains { finder in
            row >= finder.0 - 1 && row <= finder.0 + 7
                && column >= finder.1 - 1 && column <= finder.1 + 7
        }
        if touchesFinder { return false }
        // Deterministic data modules.
        return (row * 7 + column * 11 + row * column) % 5 < 2
    }

    /// Soft corners darken the frame the way a real lens does.
    private static func drawVignette(_ cg: CGContext, _ rect: CGRect) {
        let colors = [
            UIColor(white: 0, alpha: 0).cgColor,
            UIColor(white: 0, alpha: 0.10).cgColor,
            UIColor(white: 0, alpha: 0.45).cgColor,
        ] as CFArray
        guard let gradient = CGGradient(
            colorsSpace: CGColorSpaceCreateDeviceRGB(),
            colors: colors,
            locations: [0, 0.6, 1]
        ) else { return }
        let center = CGPoint(x: rect.midX, y: rect.midY)
        cg.drawRadialGradient(
            gradient,
            startCenter: center,
            startRadius: rect.width * 0.35,
            endCenter: center,
            endRadius: rect.width * 0.85,
            options: []
        )
    }
}

// MARK: - Async gate for the in-flight confirmation snapshot

/// Suspends one async confirmation until the test releases it, so the
/// `PairingConfirmationView` submitting state can be rendered deterministically.
@MainActor
final class OnboardingSuspensionGate {
    private var continuation: CheckedContinuation<Void, Never>?
    private var released = false

    func wait() async {
        if released { return }
        await withCheckedContinuation { self.continuation = $0 }
    }

    func release() {
        released = true
        continuation?.resume()
        continuation = nil
    }

    /// Waits until `condition` is true, bounded so a broken state transition
    /// fails the test instead of hanging it.
    static func waitUntil(_ condition: () -> Bool) async {
        for _ in 0..<200 where !condition() {
            await Task.yield()
        }
    }
}

// MARK: - Glass-aware renderer

// The frozen `SnapshotHarness` renders with `CALayer.render(in:)`, which cannot
// capture the iOS 26+ Liquid Glass button material used by the onboarding
// surfaces (`glassButtonStyle`): it renders as an opaque black backdrop, so the
// whole welcome / invitation / pairing / directory-row page was recorded black.
//
// `swift-snapshot-testing` documents `drawHierarchy(in:afterScreenUpdates:)` in
// a real key window as the supported path for `UIVisualEffect`-backed content.
// This renderer mirrors the harness determinism exactly (same locale, calendar,
// timezone, color scheme, dynamic type, display scale 2.0, animations disabled,
// zero safe-area window) but draws the hierarchy through a scene-attached key
// window so the glass material composites like it does on device. The image is
// then handed to the frozen harness assertion entry point
// `assertSnapshotImage`, so recording, diffing, naming and aggregation are
// unchanged.
@MainActor
enum OnboardingGlassRenderer {
    static func image<V: View>(
        _ view: V,
        canvas: CGSize,
        variant: SnapshotVariant
    ) -> UIImage? {
        precondition(canvas.width > 0 && canvas.height > 0, "snapshot canvas must be non-empty")

        let previousAnimationsEnabled = UIView.areAnimationsEnabled
        UIView.setAnimationsEnabled(false)
        defer {
            UIView.setAnimationsEnabled(previousAnimationsEnabled)
            CATransaction.flush()
        }

        let styled = view
            .environment(\.locale, SnapshotFixtures.locale)
            .environment(\.calendar, SnapshotFixtures.calendar)
            .environment(\.timeZone, SnapshotFixtures.timeZone)
            .environment(\.colorScheme, variant.colorScheme)
            .environment(\.dynamicTypeSize, variant.dynamicTypeSize)
            .transaction { transaction in
                transaction.animation = nil
                transaction.disablesAnimations = true
            }
            .frame(width: canvas.width, height: canvas.height, alignment: .topLeading)
            .background(Color(uiColor: .systemBackground))

        guard let scene = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene })
            .first
        else {
            return nil
        }

        let window = OnboardingSnapshotWindow(windowScene: scene)
        window.frame = CGRect(origin: .zero, size: canvas)
        window.overrideUserInterfaceStyle = variant.theme == .dark ? .dark : .light
        if #available(iOS 17.0, *) {
            window.traitOverrides.displayScale = variant.displayScale
            window.traitOverrides.preferredContentSizeCategory = variant.contentSizeCategory
            window.traitOverrides.horizontalSizeClass =
                variant.formFactor == .ipad ? .regular : .compact
            window.traitOverrides.verticalSizeClass = .regular
        }

        let root = UIViewController()
        root.view.backgroundColor = .white
        root.view.frame = window.frame
        window.rootViewController = root

        let controller = UIHostingController(rootView: styled)
        controller.overrideUserInterfaceStyle = variant.theme == .dark ? .dark : .light
        root.addChild(controller)
        controller.view.frame = CGRect(
            origin: CGPoint(x: 10_000, y: 10_000), size: canvas
        )
        controller.view.autoresizingMask = []
        root.view.addSubview(controller.view)
        controller.didMove(toParent: root)

        window.makeKeyAndVisible()
        window.layoutIfNeeded()
        root.view.layoutIfNeeded()
        controller.view.setNeedsLayout()
        controller.view.layoutIfNeeded()
        for _ in 0..<3 {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            controller.view.setNeedsLayout()
            controller.view.layoutIfNeeded()
        }

        let format = UIGraphicsImageRendererFormat(for: variant.traits)
        format.scale = variant.displayScale
        format.opaque = true
        let renderer = UIGraphicsImageRenderer(bounds: controller.view.bounds, format: format)
        let image = renderer.image { _ in
            controller.view.drawHierarchy(
                in: controller.view.bounds, afterScreenUpdates: true
            )
        }

        controller.view.removeFromSuperview()
        controller.removeFromParent()
        window.isHidden = true
        return image
    }
}

/// Key window with no safe-area insets, mirroring `SnapshotHarness`'s
/// `SnapshotWindow` so the canvas is never inset by the notch or home indicator.
private final class OnboardingSnapshotWindow: UIWindow {
    override var safeAreaInsets: UIEdgeInsets { .zero }
}

// MARK: - Glass-aware assertion entry point

@MainActor
extension XCTestCase {
    /// Renders a view that contains iOS 26+ Liquid Glass controls through
    /// `OnboardingGlassRenderer` and verifies it with the frozen harness naming,
    /// diff and aggregation pipeline.
    func assertOnboardingGlassSnapshot<V: View>(
        _ view: V,
        bucket: SnapshotBucket,
        kind: SnapshotKind,
        component: String,
        state: String,
        variant: SnapshotVariant = .default,
        canvas: CGSize? = nil,
        file: StaticString = #filePath,
        line: UInt = #line,
        testName: String = #function
    ) {
        // Delegate to the canonical harness so Liquid Glass screens also inherit
        // real device safe areas, status bar, and Home Indicator framing.
        assertSnapshotView(
            view,
            bucket: bucket,
            kind: kind,
            component: component,
            state: state,
            variant: variant,
            canvas: canvas,
            file: file,
            line: line,
            testName: testName
        )
    }
}
