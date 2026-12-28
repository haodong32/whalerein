// Bucket `07-settings`: the settings sheet and its secondary pages, the
// diagnostics sheet, the dangerous-action confirmation copy, and the Debug
// developer surfaces (developer tools, bootstrap developer tools, state
// gallery, StreamMarkdown showcase).
//
// Every class is prefixed `Bucket07` so one run selects the whole bucket with
// `--only Bucket07` (the filter is a literal substring of the XCTest id). One
// snapshot per test method; one class per component group so a single surface
// also re-records in seconds with `--only <Class>`. Views are value-driven:
// models are constructed directly and their public seams
// (`requestConfirmation`, `perform`, `apply`, `load`, `share`,
// `logExportOverride`, `captureOverride`) are used to reach the state before
// rendering. The fixed `SnapshotFixtures.buildInfo` is injected by
// `Fixtures_07Settings.swift` so developer pages never show the per-build
// generated metadata.
//
// Known gaps are listed in the bucket report: the compile-time DevTools entry
// (Debug always includes it), the confirmation alert card material (the
// dangerous-action goldens present a real `UIAlertController` through
// `assertSnapshotAlert`, which captures its labels and buttons but not the
// Liquid-Glass card; the live `.alert` modifiers remain the source of truth),
// the post-export diagnostics status line (both capture-bearing frames,
// `idle-loading` and `loaded`, are pinned by the model's Debug
// `captureOverride` seam, so neither depends on Core's generated
// `source:<fingerprint>` revision; see `Bucket07DiagnosticsSnapshots`), the
// settings-service switching spinner, the expanded diagnostics report
// disclosure, and the state-gallery search text (private `@State`; filtered
// projection is covered by a preview built from the same catalog and filter
// predicate).

import SwiftUI
import XCTest

@testable import WhaleRein

// MARK: - Settings sheet

@MainActor
final class Bucket07SettingsSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
        SettingsBucketFixtures.installWrapCodeLinesDefault(false)
    }

    override func tearDown() {
        SettingsBucketFixtures.removeWrapCodeLinesDefault()
        super.tearDown()
    }

    private func parentSessions() throws -> some View {
        let bridge = try SettingsBucketFixtures.scenarioBridge()
        return SessionBucketFixtures.sessionListScreen(bridge)
    }

    func test_cloudSignedIn() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-signed-in"
        )
    }

    func test_cloudSignedOut() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(account: nil),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-signed-out"
        )
    }

    func test_cloudSignOutPending() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount,
                logoutPending: true
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-sign-out-pending"
        )
    }

    func test_cloudSigningOut() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount,
                isSigningOut: true
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-signing-out"
        )
    }

    func test_standalone() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.standaloneSettingsScreen(
                hosts: [
                    SettingsBucketFixtures.hostRow(
                        hostId: "host-local", displayName: "Local Host", online: true
                    )
                ]
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "standalone"
        )
    }

    func test_standaloneComputers() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.standaloneSettingsScreen(
                hosts: [
                    SettingsBucketFixtures.hostRow(
                        hostId: "host-local", displayName: "Local Host", online: true
                    ),
                    SettingsBucketFixtures.hostRow(
                        hostId: "host-studio", displayName: "Studio Mac", online: false
                    ),
                ]
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "standalone-computers"
        )
    }

    func test_cloudSignedIn_dark() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-signed-in",
            variant: .dark
        )
    }

    func test_standalone_largeFont() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.standaloneSettingsScreen(
                hosts: [
                    SettingsBucketFixtures.hostRow(
                        hostId: "host-local", displayName: "Local Host", online: true
                    )
                ]
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "standalone",
            variant: .largeFont
        )
    }

    /// Proves the new Preferences toggle renders its on state, not just that
    /// the row exists: the fixture pins `@AppStorage` before rendering.
    func test_cloudSignedIn_wrapCodeLinesEnabled() throws {
        assertSnapshotSheet(
            background: try parentSessions(),
            sheet: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount,
                wrapCodeLines: true
            ),
            detent: .large,
            showGrabber: false,
            bucket: .settings,
            kind: .screen,
            component: "settings",
            state: "cloud-signed-in-wrap-code-lines"
        )
    }
}

// MARK: - Dangerous-action confirmation copy

@MainActor
final class Bucket07SettingsConfirmationSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_forgetDevice() throws {
        let model = SettingsBucketFixtures.settingsModel(
            bridge: try SettingsBucketFixtures.scenarioBridge()
        )
        assertSnapshotAlert(
            background: SettingsBucketFixtures.deviceManagementScreen(model: model),
            title: L10n.settingsForgetConfirm.string,
            cancelTitle: L10n.commonCancel.string,
            confirmTitle: L10n.settingsForget.string,
            bucket: .settings,
            component: "settings-confirmation-alert",
            state: "forget-device"
        )
    }

    func test_signOutCloud() throws {
        // Production attaches the Cloud sign-out confirmation to `SettingsView`
        // (`SettingsSignOutSection`); the service-mode page owns a different
        // confirmation (switch service) and is not this alert's parent.
        assertSnapshotAlert(
            background: try SettingsBucketFixtures.cloudSettingsScreen(
                account: SettingsBucketFixtures.cloudAccount
            ),
            title: L10n.settingsSignOutConfirmTitle.string,
            message: L10n.settingsSignOutConfirmMessage.string,
            cancelTitle: L10n.commonCancel.string,
            confirmTitle: L10n.cloudSignOut.string,
            bucket: .settings,
            component: "settings-confirmation-alert",
            state: "sign-out-cloud"
        )
    }

    func test_switchService() {
        let context = SettingsBucketFixtures.serviceSelection(activeInstance: .cloudProduction)
        assertSnapshotAlert(
            background: SettingsBucketFixtures.serviceScreen(context: context),
            title: L10n.serviceSwitchTitle.string,
            message: L10n.serviceSwitchMessage.string,
            cancelTitle: L10n.commonCancel.string,
            confirmTitle: L10n.serviceSwitchAction.string,
            bucket: .settings,
            component: "settings-confirmation-alert",
            state: "switch-service"
        )
    }
}

// MARK: - Device management

@MainActor
final class Bucket07SettingsDeviceManagementSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_idle() throws {
        assertSnapshotView(
            SettingsBucketFixtures.deviceManagementScreen(
                model: SettingsBucketFixtures.settingsModel(bridge: try SettingsBucketFixtures.scenarioBridge())
            ),
            bucket: .settings,
            kind: .screen,
            component: "settings-device-management",
            state: "idle",
            canvas: SettingsBucketFixtures.deviceManagementCanvas
        )
    }

    // The `forgotten` and `failed` outcome footnotes are cleared by
    // `SettingsDeviceManagementView.onAppear { settings.clearOutcome() }`
    // before the offscreen render can capture them (the appearance callback
    // runs during layout), so both frames would be byte-identical to `idle`.
    // They are documented gaps; the state machine itself is covered by unit
    // tests, and the danger-action copy is locked by
    // `settings-confirmation-alert`.
}

// MARK: - Service mode

@MainActor
final class Bucket07SettingsServiceSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_cloudProductionActive() {
        assertSnapshotView(
            SettingsBucketFixtures.serviceScreen(
                context: SettingsBucketFixtures.serviceSelection(
                    activeInstance: .cloudProduction
                )
            ),
            bucket: .settings,
            kind: .screen,
            component: "settings-service",
            state: "cloud-production-active",
            canvas: SettingsBucketFixtures.serviceCanvas
        )
    }

    func test_standaloneActive() {
        assertSnapshotView(
            SettingsBucketFixtures.serviceScreen(
                context: SettingsBucketFixtures.serviceSelection(activeInstance: .standalone)
            ),
            bucket: .settings,
            kind: .screen,
            component: "settings-service",
            state: "standalone-active",
            canvas: SettingsBucketFixtures.serviceCanvas
        )
    }

    func test_configurationFailure() {
        assertSnapshotView(
            SettingsBucketFixtures.serviceScreen(
                context: SettingsBucketFixtures.missingConfigurationSelection()
            ),
            bucket: .settings,
            kind: .screen,
            component: "settings-service",
            state: "configuration-failure",
            canvas: SettingsBucketFixtures.serviceCanvas
        )
    }
}

// MARK: - Support (diagnostics preview + log export)

@MainActor
final class Bucket07SettingsSupportSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    private func readyModel() throws -> (SettingsModel, AppStateBridge) {
        let bridge = try SettingsBucketFixtures.scenarioBridge()
        return (SettingsBucketFixtures.settingsModel(bridge: bridge), bridge)
    }

    func test_idle() throws {
        let (settings, bridge) = try readyModel()
        assertSnapshotView(
            SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            bucket: .settings,
            kind: .screen,
            component: "settings-support",
            state: "idle",
            canvas: SettingsBucketFixtures.supportCanvas
        )
    }

    func test_exportPreparing() async throws {
        let (settings, bridge) = try readyModel()
        settings.logExportOverride = {
            // Held in the preparing phase while the snapshot is rendered.
            try await Task.sleep(nanoseconds: 5_000_000_000)
            return SettingsBucketFixtures.dataDirectory
                .appendingPathComponent("prepared-logs.json")
        }
        let task = Task { await settings.prepareLogExport() }
        for _ in 0..<10_000 where !settings.isPreparingLogExport {
            await Task.yield()
        }
        assertSnapshotView(
            SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            bucket: .settings,
            kind: .screen,
            component: "settings-support",
            state: "export-preparing",
            canvas: SettingsBucketFixtures.supportCanvas
        )
        task.cancel()
        settings.dismissLogShare()
    }

    func test_exportFailed() async throws {
        let (settings, bridge) = try readyModel()
        settings.logExportOverride = { throw ShellError(.internal) }
        await settings.prepareLogExport()
        assertSnapshotView(
            SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            bucket: .settings,
            kind: .screen,
            component: "settings-support",
            state: "export-failed",
            canvas: SettingsBucketFixtures.supportCanvas
        )
    }
}

// MARK: - Diagnostics sheet

@MainActor
final class Bucket07DiagnosticsSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    /// The sheet's own `.task` starts the load; the Debug model seam holds the
    /// capture open so the spinner frame is deterministic instead of racing
    /// the asynchronous Core capture.
    func test_idleLoading() throws {
        let bridge = try SettingsBucketFixtures.scenarioBridge()
        let settings = SettingsBucketFixtures.settingsModel(bridge: bridge)
        assertSnapshotSheet(
            background: SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            sheet: SettingsBucketFixtures.diagnosticsScreen(
                model: SettingsBucketFixtures.diagnosticsLoadingModel()
            ),
            detent: .large,
            bucket: .settings,
            component: "diagnostics",
            state: "idle-loading",
            settle: .none
        )
    }

    func test_failed() async throws {
        let bridge = try SettingsBucketFixtures.scenarioBridge()
        let settings = SettingsBucketFixtures.settingsModel(bridge: bridge)
        let model = SettingsBucketFixtures.diagnosticsModel(bridge: nil)
        await model.load()
        assertSnapshotSheet(
            background: SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            sheet: SettingsBucketFixtures.diagnosticsScreen(model: model),
            detent: .large,
            bucket: .settings,
            component: "diagnostics",
            state: "failed"
        )
    }

    /// The loaded frame renders the capture's summary, version facts and Host
    /// rows, none of which can come from a live bridge here: the Debug
    /// `DiagnosticsModel.captureOverride` seam in
    /// `SettingsBucketFixtures.diagnosticsLoadedModel()` replaces the bridge
    /// capture wholesale with one fixed synthetic capture, so the baseline
    /// never embeds Core's generated `source:<fingerprint>` revision or a real
    /// Host fact. The model is loaded before the sheet renders, matching
    /// `test_failed`; the sheet's own `.task` then sees `.loaded` and no-ops.
    func test_loaded() async throws {
        let bridge = try SettingsBucketFixtures.scenarioBridge()
        let settings = SettingsBucketFixtures.settingsModel(bridge: bridge)
        assertSnapshotSheet(
            background: SettingsBucketFixtures.supportScreen(settings: settings, bridge: bridge),
            sheet: SettingsBucketFixtures.diagnosticsScreen(
                model: await SettingsBucketFixtures.diagnosticsLoadedModel()
            ),
            detent: .large,
            bucket: .settings,
            component: "diagnostics",
            state: "loaded"
        )
    }

    // Both capture-bearing frames are pinned by the Debug
    // `DiagnosticsModel.captureOverride` seam rather than by Core:
    // `SettingsBucketFixtures.diagnosticsLoadingModel()` holds the initial load
    // in `.loading`, and `diagnosticsLoadedModel()` injects the fixed capture,
    // so neither baseline depends on Core's live `source:<fingerprint>`
    // revision. The seam compiles out of Release. The export-completed status
    // line is cleared by `DiagnosticsView`'s own `.task`
    // (`clearTerminalShareFeedback`) before the offscreen render, and the
    // system share sheet is not part of the rendering layer, so the
    // post-export diagnostics frame is a documented gap. Log export states are
    // covered on the support page (`settings-support/export-*`).
}

// MARK: - Developer tools

@MainActor
final class Bucket07DeveloperToolsSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_fixtureEnvironment() throws {
        let runtime = try SettingsBucketFixtures.appRuntime(usesFixtures: true)
        assertSnapshotView(
            SettingsBucketFixtures.developerToolsScreen(runtime: runtime),
            bucket: .settings,
            kind: .screen,
            component: "developer-tools",
            state: "fixture-environment",
            canvas: SettingsBucketFixtures.developerToolsCanvas
        )
    }

    func test_liveEnvironment() throws {
        let runtime = try SettingsBucketFixtures.appRuntime(usesFixtures: false)
        assertSnapshotView(
            SettingsBucketFixtures.developerToolsScreen(runtime: runtime),
            bucket: .settings,
            kind: .screen,
            component: "developer-tools",
            state: "live-environment",
            canvas: SettingsBucketFixtures.developerToolsCanvas
        )
    }

    func test_buildMetadata() {
        // Proves the fixed BuildInfo fixture: channel/version/commit/branch/build
        // time are the shared fixture values, not the generated plist.
        assertSnapshotView(
            SettingsBucketFixtures.developerBuildSection(),
            bucket: .settings,
            kind: .component,
            component: "developer-build-metadata",
            state: "dev-channel",
            canvas: SettingsBucketFixtures.buildSectionCanvas
        )
    }
}

// MARK: - Bootstrap developer tools

@MainActor
final class Bucket07BootstrapDeveloperToolsSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_startupLoading() {
        assertSnapshotView(
            SettingsBucketFixtures.bootstrapDeveloperToolsScreen(
                runtime: nil,
                canOpenApp: true
            ),
            bucket: .settings,
            kind: .screen,
            component: "bootstrap-developer-tools",
            state: "startup-loading",
            canvas: SettingsBucketFixtures.bootstrapCanvas
        )
    }

    func test_runtimeReady() throws {
        let runtime = try SettingsBucketFixtures.appRuntime(usesFixtures: true)
        assertSnapshotView(
            SettingsBucketFixtures.bootstrapDeveloperToolsScreen(
                runtime: runtime,
                canOpenApp: false
            ),
            bucket: .settings,
            kind: .screen,
            component: "bootstrap-developer-tools",
            state: "runtime-ready",
            canvas: SettingsBucketFixtures.bootstrapCanvas
        )
    }
}

// MARK: - State gallery

@MainActor
final class Bucket07StateGallerySnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    func test_defaultList() {
        assertSnapshotView(
            SettingsBucketFixtures.stateGalleryContent(
                currentScenario: "settings.baseline",
                isApplying: false
            ),
            bucket: .settings,
            kind: .screen,
            component: "state-gallery",
            state: "default-list",
            canvas: SettingsBucketFixtures.galleryCanvas
        )
    }

    func test_applying() {
        assertSnapshotView(
            SettingsBucketFixtures.stateGalleryContent(
                currentScenario: "settings.baseline",
                isApplying: true
            ),
            bucket: .settings,
            kind: .screen,
            component: "state-gallery",
            state: "applying",
            canvas: SettingsBucketFixtures.galleryCanvas
        )
    }

    func test_searchFiltered() {
        // Search text is private `@State` in the real view; this preview applies
        // the same filter predicate and row layout with a fixed query.
        assertSnapshotView(
            StateGalleryFilteredPreview(query: "conversation"),
            bucket: .settings,
            kind: .screen,
            component: "state-gallery",
            state: "search-filtered",
            canvas: SettingsBucketFixtures.galleryCanvas
        )
    }
}

// MARK: - StreamMarkdown showcase

@MainActor
final class Bucket07StreamMarkdownShowcaseSnapshots: XCTestCase {
    override func setUp() {
        super.setUp()
        SnapshotBuildInfo07.install()
    }

    // The page frame is a documented gap: the offscreen render captures the
    // page chrome only (the embedded StreamMarkdown body and the simulated
    // streaming timer do not flush through the harness), and its header/byte
    // counter depend on that timer. The real streaming content is covered by
    // `stream-markdown-showcase-streaming`.
    func test_streamingMidState() {
        assertSnapshotView(
            SettingsBucketFixtures.markdownShowcaseStreaming(),
            bucket: .settings,
            kind: .component,
            component: "stream-markdown-showcase-streaming",
            state: "mid-stream-prefix",
            canvas: SettingsBucketFixtures.showcaseStreamingCanvas
        )
    }
}
