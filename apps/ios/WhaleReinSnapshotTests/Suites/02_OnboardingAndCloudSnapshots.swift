// Bucket `02-onboarding`: Cloud welcome / sign-in, Cloud sign-in progress,
// auto-connecting, the Cloud computer directory, the scan-first Standalone
// pairing container (unpaired root), pairing confirmation, the client-service
// selector and the directory host row.
//
// Every state is pushed directly into the presentation models
// (`CloudSignInModel`, `StandalonePairingFlowModel`) or read from the Core shell
// projection built by `Support/Fixtures_02Onboarding.swift`; no test drives a
// live Cloud account, system auth sheet, camera or Host. One snapshot per test
// method, grouped into one class per surface. All classes share the `Onboarding`
// prefix so `--only Onboarding` records/verifies the whole bucket in one run.
//
// Surfaces that contain the iOS 26+ Liquid Glass button material are rendered
// through `assertOnboardingGlassSnapshot` (see the renderer note in
// `Fixtures_02Onboarding.swift`); the remaining surfaces use the frozen
// `SnapshotHarness` renderer.
//
// The pairing root is rendered through the same view the app uses, with injected
// camera seams: the Simulator's missing-camera state for the fallback, and
// deterministic stand-in captures for the authorized / requesting / denied
// scanner states, so no snapshot depends on camera hardware.

import SwiftUI
import XCTest

@testable import WhaleRein

// MARK: - Cloud welcome, sign-in progress and auto-connecting

@MainActor
final class OnboardingCloudSignInSnapshots: XCTestCase {
    func test_welcomeSignedOut() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(cloud: OnboardingBucketFixtures.signedOutModel()),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-welcome",
            state: "signed-out"
        )
    }

    func test_welcomeSignedOut_dark() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(cloud: OnboardingBucketFixtures.signedOutModel()),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-welcome",
            state: "signed-out",
            variant: .dark
        )
    }

    func test_welcomeSignInError() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.signedOutModel(errorCode: .unavailable)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-welcome",
            state: "sign-in-error"
        )
    }

    func test_signInProgressStarting() {
        assertSnapshotView(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.busyModel(.starting)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-sign-in-progress",
            state: "starting"
        )
    }

    func test_signInProgressAuthorizing() {
        assertSnapshotView(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.busyModel(.authorizing)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-sign-in-progress",
            state: "authorizing"
        )
    }

    func test_signInProgressCompleting() {
        assertSnapshotView(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.busyModel(.completing)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-sign-in-progress",
            state: "completing"
        )
    }

    func test_autoConnecting() {
        assertSnapshotView(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.autoConnectingModel()
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-auto-connecting",
            state: "auto-connecting"
        )
    }

    func test_welcomeActions() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.cloudWelcomeActionsComponent(),
            bucket: .onboarding,
            kind: .component,
            component: "cloud-welcome-actions",
            state: "signed-out",
            canvas: CGSize(width: 393, height: 160)
        )
    }
}

// MARK: - Cloud computer directory

@MainActor
final class OnboardingCloudDirectorySnapshots: XCTestCase {
    func test_loading() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(.loading)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "loading"
        )
    }

    func test_empty() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(.empty)
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "empty"
        )
    }

    func test_unavailable() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(.unavailable(.timeout))
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "unavailable"
        )
    }

    func test_loadedHosts() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(
                    .loaded(OnboardingBucketFixtures.directoryHosts)
                )
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "loaded"
        )
    }

    func test_loadedHosts_dark() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(
                    .loaded(OnboardingBucketFixtures.directoryHosts)
                )
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "loaded",
            variant: .dark
        )
    }

    func test_refreshFailedRetainsRows() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.rootView(
                cloud: OnboardingBucketFixtures.directoryModel(
                    .loaded(OnboardingBucketFixtures.directoryHosts),
                    errorCode: .timeout
                )
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "cloud-directory",
            state: "refresh-failed"
        )
    }
}

// MARK: - Standalone pairing root (scan-first container)

@MainActor
final class OnboardingStandalonePairingSnapshots: XCTestCase {
    private func welcomeBackground() -> some View {
        OnboardingBucketFixtures.rootView(cloud: OnboardingBucketFixtures.signedOutModel())
    }

    private func scannerBackground() throws -> some View {
        OnboardingBucketFixtures.standalonePairingFlowView(
            try OnboardingBucketFixtures.standalonePairingModel(),
            capture: OnboardingAuthorizedQRCodeScanner()
        )
    }

    /// The unpaired Standalone root on the Simulator: no camera, so the scanner
    /// degrades in place to the manual-paste fallback with the bottom action bar.
    func test_rootCameraUnavailable() throws {
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                try OnboardingBucketFixtures.standalonePairingModel()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "camera-unavailable"
        )
    }

    /// A healthy authorized camera: the viewfinder hosts a deterministic
    /// runtime-drawn preview frame standing in for the Simulator's missing
    /// camera, with the reticle, hint and bottom action bar over it.
    func test_scannerAuthorized() throws {
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                try OnboardingBucketFixtures.standalonePairingModel(),
                capture: OnboardingAuthorizedQRCodeScanner()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-authorized"
        )
    }

    /// The zero-confirmation path: Core verifies the QR fingerprint for an HTTPS
    /// invitation, so the flow never shows the fingerprint page. The viewfinder
    /// stays visible under the frosted "Connecting…" card while the shell waits
    /// for the terminal pairing result.
    func test_scannerConnecting() throws {
        let model = try OnboardingBucketFixtures.standalonePairingModel()
        OnboardingBucketFixtures.setPairingStatus(model, busy: true, completed: false)
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                model,
                capture: OnboardingAuthorizedQRCodeScanner()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-connecting"
        )
    }

    /// Core confirmed the Host: the same glass card flips to the "Paired"
    /// checkmark for the brief confirmation before the shell dismisses into the
    /// app, instead of flashing a bare spinner.
    func test_scannerPaired() throws {
        let model = try OnboardingBucketFixtures.standalonePairingModel()
        OnboardingBucketFixtures.setPairingStatus(model, busy: false, completed: true)
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                model,
                capture: OnboardingAuthorizedQRCodeScanner()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-paired"
        )
    }

    /// The authorized scanner with a pairing link on the pasteboard: the
    /// clipboard quick-use pill floats under the viewfinder.
    func test_scannerAuthorizedClipboard() throws {
        let model = try OnboardingBucketFixtures.standalonePairingModel()
        // The flow's own `.task` probe runs during rendering; setting the state
        // here as well keeps the snapshot independent of that timing.
        model.viewAppeared(hasClipboardStrings: true)
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                model,
                capture: OnboardingAuthorizedQRCodeScanner(),
                hasClipboardStrings: true
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-authorized-clipboard"
        )
    }

    /// The pre-request state: the scanner renders its spinner until the
    /// permission is resolved, with the bottom action bar still available.
    func test_scannerRequesting() throws {
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                try OnboardingBucketFixtures.standalonePairingModel(),
                capture: OnboardingRequestingQRCodeScanner()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-requesting"
        )
    }

    /// AC-09 evidence: a denied camera degrades in place to "Open Settings" plus
    /// the paste fallback, so pairing never dead-ends on the permission.
    func test_scannerDenied() throws {
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                try OnboardingBucketFixtures.standalonePairingModel(),
                capture: OnboardingDeniedQRCodeScanner()
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "scanner-denied"
        )
    }

    /// A pairing link on the pasteboard floats the "use it" pill under the
    /// viewfinder. The snapshot fixes the probe so the state never depends on the
    /// Simulator pasteboard.
    func test_clipboardQuickUsePill() throws {
        let model = try OnboardingBucketFixtures.standalonePairingModel()
        // The flow's own `.task` probe runs during rendering; setting the state
        // here as well keeps the snapshot independent of that timing.
        model.viewAppeared(hasClipboardStrings: true)
        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(
                model,
                hasClipboardStrings: true
            ),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "clipboard-pill"
        )
    }

    func test_manualLinkDrawer() throws {
        assertSnapshotSheet(
            background: try scannerBackground(),
            sheet: NavigationStack {
                StandalonePairingLinkDrawer(
                    text: .constant(""),
                    isBusy: false,
                    onSubmit: {},
                    onPaste: {},
                    onClose: {}
                )
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(L10n.commonClose.key) {}
                    }
                }
            },
            detent: .medium,
            showGrabber: true,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "manual-link-drawer"
        )
    }

    func test_caDrawer() throws {
        assertSnapshotSheet(
            background: try scannerBackground(),
            sheet: NavigationStack {
                StandalonePairingCADrawer(
                    statusKey: .standalonePairingCANotConfigured,
                    hasCA: false,
                    isWorking: false,
                    showsPEMField: .constant(false),
                    pemText: .constant(""),
                    onImportFile: {},
                    onImportPEM: {},
                    onRemove: {},
                    onClose: {}
                )
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(L10n.commonClose.key) {}
                    }
                }
            },
            detent: .medium,
            showGrabber: true,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "ca-drawer"
        )
    }

    /// Fingerprint page fed by Core's preflight. The plaintext HTTP origin raises
    /// the yellow warning next to the server address and fingerprint.
    func test_confirmationPlaintextWarning() async throws {
        let model = try OnboardingBucketFixtures.standalonePairingModel(
            preflight: OnboardingBucketFixtures.plaintextPreflight
        )
        await model.submitLink(OnboardingBucketFixtures.insecureLink)
        // Core's scenario attempt publishes the confirmed prompt through the
        // projection; the snapshot waits for that one push instead of polling an
        // internal state machine.
        for _ in 0..<400 where model.prompt == nil {
            try? await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertNotNil(model.prompt, "the fingerprint page needs the confirmed prompt")

        assertSnapshotSheet(
            background: welcomeBackground(),
            sheet: OnboardingBucketFixtures.standalonePairingFlowView(model),
            detent: .large,
            showGrabber: false,
            bucket: .onboarding,
            kind: .screen,
            component: "standalone-pairing",
            state: "confirmation-plaintext"
        )
    }
}

// MARK: - Pairing confirmation

@MainActor
final class OnboardingPairingConfirmationSnapshots: XCTestCase {
    func test_pendingConfirmation() throws {
        let flowModel = try OnboardingBucketFixtures.standalonePairingModel()
        assertSnapshotSheet(
            background: OnboardingBucketFixtures.standalonePairingFlowView(flowModel),
            sheet: OnboardingBucketFixtures.pairingConfirmationSheet(),
            detent: .medium,
            bucket: .onboarding,
            component: "pairing-confirmation",
            state: "pending"
        )
    }

    func test_submittingConfirmation() throws {
        let flowModel = try OnboardingBucketFixtures.standalonePairingModel()
        assertSnapshotSheet(
            background: OnboardingBucketFixtures.standalonePairingFlowView(flowModel),
            sheet: OnboardingBucketFixtures.pairingConfirmationSheet(isConfirming: true),
            detent: .medium,
            bucket: .onboarding,
            component: "pairing-confirmation",
            state: "submitting"
        )
    }
}

// MARK: - Service selection and configuration failure

@MainActor
final class OnboardingServiceSelectionSnapshots: XCTestCase {
    func test_cloudAndStandaloneChoice() {
        assertSnapshotView(
            OnboardingBucketFixtures.serviceSelectionView(),
            bucket: .onboarding,
            kind: .component,
            component: "service-selection",
            state: "cloud-standalone"
        )
    }

    func test_configurationFailure() {
        assertSnapshotView(
            OnboardingBucketFixtures.serviceConfigurationFailureView(retry: nil),
            bucket: .onboarding,
            kind: .component,
            component: "service-configuration-failure",
            state: "no-retry"
        )
    }

    func test_configurationFailureRetryAvailable() {
        assertSnapshotView(
            OnboardingBucketFixtures.serviceConfigurationFailureView(retry: { false }),
            bucket: .onboarding,
            kind: .component,
            component: "service-configuration-failure",
            state: "retry-available"
        )
    }

    func test_fixtureServiceNotice() {
        assertSnapshotView(
            OnboardingBucketFixtures.fixtureServiceNoticeView(),
            bucket: .onboarding,
            kind: .component,
            component: "fixture-service-notice",
            state: "fixture"
        )
    }
}

// MARK: - Cloud directory host row matrix

@MainActor
final class OnboardingCloudDirectoryHostRowSnapshots: XCTestCase {
    func test_authorizedConnected() throws {
        try assertRow(
            "authorized-connected",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedDegraded() throws {
        try assertRow(
            "authorized-degraded",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedConnecting() throws {
        try assertRow(
            "authorized-connecting",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedReconnecting() throws {
        try assertRow(
            "authorized-reconnecting",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedOffline() throws {
        try assertRow(
            "authorized-offline",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedUnavailable() throws {
        try assertRow(
            "authorized-unavailable",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_eligibleOnline() throws {
        try assertRow(
            "eligible-online",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_eligibleOffline() throws {
        try assertRow(
            "eligible-offline",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_unavailableRow() throws {
        try assertRow(
            "unavailable",
            variant: .default,
            canvas: OnboardingBucketFixtures.componentCanvas
        )
    }

    func test_authorizedOffline_largeFont() throws {
        try assertRow(
            "authorized-offline",
            variant: .largeFont,
            canvas: OnboardingBucketFixtures.largeFontRowCanvas
        )
    }

    // MARK: - Helpers

    private func assertRow(
        _ identifier: String,
        variant: SnapshotVariant,
        canvas: CGSize
    ) throws {
        guard let fixture = OnboardingBucketFixtures.hostRowMatrix.first(where: {
            $0.identifier == identifier
        }) else {
            XCTFail("missing host-row fixture \(identifier)")
            return
        }
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.hostRowSurface(
                host: fixture.host,
                cloud: OnboardingBucketFixtures.directoryModel(
                    .loaded(OnboardingBucketFixtures.directoryHosts)
                )
            ),
            bucket: .onboarding,
            kind: .component,
            component: "cloud-directory-host-row",
            state: identifier,
            variant: variant,
            canvas: canvas
        )
    }
}
