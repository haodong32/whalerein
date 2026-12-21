// Bucket `02-onboarding`: Cloud welcome / sign-in, Cloud sign-in progress,
// auto-connecting, the Cloud computer directory, invitation entry, pairing
// confirmation, the client-service selector and the directory host row.
//
// Every state is pushed directly into the presentation models
// (`CloudSignInModel`, `PairingModel`) or into the bridge shell overlay from
// `Support/Fixtures_02Onboarding.swift`; no test drives a live Cloud account,
// system auth sheet or Host. One snapshot per test method, grouped into one
// class per surface. All classes share the `Onboarding` prefix so
// `--only Onboarding` records/verifies the whole bucket in one run.
//
// Surfaces that contain the iOS 26+ Liquid Glass button material are rendered
// through `assertOnboardingGlassSnapshot` (see the renderer note in
// `Fixtures_02Onboarding.swift`); the remaining surfaces use the frozen
// `SnapshotHarness` renderer.
//
// States that cannot be constructed without an app change are listed as gaps in
// the bucket report: the service-switch confirmation `Alert` (its presentation
// is driven by private `@State`), and the `PairingConfirmationView` failure
// state (a confirmation failure moves `prompt` to nil, which dismisses the
// sheet, so failure is only ever visible on the invitation root page, covered
// by `OnboardingInvitationSnapshots/test_failedSubmission`).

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

// MARK: - Invitation entry

@MainActor
final class OnboardingInvitationSnapshots: XCTestCase {
    func test_emptyInput() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.invitationRootView(
                pairing: OnboardingBucketFixtures.pairingModel()
            ),
            bucket: .onboarding,
            kind: .screen,
            component: "invitation",
            state: "empty-input"
        )
    }

    func test_validLinkEntered() {
        let pairing = OnboardingBucketFixtures.pairingModel()
        pairing.updateInvitation(OnboardingBucketFixtures.validLink)
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.invitationRootView(pairing: pairing),
            bucket: .onboarding,
            kind: .screen,
            component: "invitation",
            state: "valid-link"
        )
    }

    func test_parseError() async {
        let pairing = OnboardingBucketFixtures.pairingModel()
        pairing.updateInvitation(OnboardingBucketFixtures.malformedLink)
        await pairing.submit()
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.invitationRootView(pairing: pairing),
            bucket: .onboarding,
            kind: .screen,
            component: "invitation",
            state: "parse-error"
        )
    }

    /// The invitation root renders the terminal pairing failure (the
    /// confirmation sheet dismisses itself in this state).
    func test_failedSubmission() async {
        let pairing = OnboardingBucketFixtures.pairingModel()
        pairing.pairOverride = { _ in throw SessionServiceError(.unavailable) }
        pairing.updateInvitation(OnboardingBucketFixtures.validLink)
        await pairing.submit()
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.invitationRootView(pairing: pairing),
            bucket: .onboarding,
            kind: .screen,
            component: "invitation",
            state: "pairing-failed"
        )
    }

    func test_sheetForm() {
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.invitationRootView(
                pairing: OnboardingBucketFixtures.pairingModel(),
                isModal: true
            ),
            bucket: .onboarding,
            kind: .sheet,
            component: "invitation",
            state: "sheet-form"
        )
    }
}

// MARK: - Pairing confirmation

@MainActor
final class OnboardingPairingConfirmationSnapshots: XCTestCase {
    func test_pendingConfirmation() async {
        let pairing = OnboardingBucketFixtures.pairingModel()
        pairing.pairOverride = { _ in OnboardingBucketFixtures.pairingPrompt }
        pairing.updateInvitation(OnboardingBucketFixtures.validLink)
        await pairing.submit()
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.pairingConfirmationSheet(pairing: pairing),
            bucket: .onboarding,
            kind: .sheet,
            component: "pairing-confirmation",
            state: "pending"
        )
    }

    func test_submittingConfirmation() async {
        let pairing = OnboardingBucketFixtures.pairingModel()
        pairing.pairOverride = { _ in OnboardingBucketFixtures.pairingPrompt }
        let gate = OnboardingSuspensionGate()
        pairing.decideOverride = { _, _ in await gate.wait() }
        pairing.updateInvitation(OnboardingBucketFixtures.validLink)
        await pairing.submit()

        let confirmation = Task { await pairing.confirm() }
        await OnboardingSuspensionGate.waitUntil { pairing.isBusy }
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.pairingConfirmationSheet(pairing: pairing),
            bucket: .onboarding,
            kind: .sheet,
            component: "pairing-confirmation",
            state: "submitting"
        )
        gate.release()
        await confirmation.value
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
        let appState: AppStateBridge?
        if fixture.requiresBridge {
            appState = try OnboardingBucketFixtures.hostRowBridge()
        } else {
            appState = nil
        }
        assertOnboardingGlassSnapshot(
            OnboardingBucketFixtures.hostRowSurface(
                host: fixture.host,
                cloud: OnboardingBucketFixtures.directoryModel(
                    .loaded(OnboardingBucketFixtures.directoryHosts)
                ),
                appState: appState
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
