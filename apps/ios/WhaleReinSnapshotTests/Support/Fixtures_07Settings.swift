// Deterministic fixtures for the `07-settings` golden-snapshot bucket.
//
// The bucket covers the settings sheet, its device-management / service /
// support children, the diagnostics sheet, the dangerous-action confirmation
// copy, and the Debug developer pages (developer tools, bootstrap developer
// tools, state gallery, StreamMarkdown showcase).
//
// Everything here is value-driven: `SettingsModel` / `DiagnosticsModel` /
// `AccountSettingsModel` / `CloudSignInModel` are built directly and their
// public `requestConfirmation` / `perform` / `apply` seams are used to reach a
// state before rendering. Core is only used through the deterministic
// `AppStateBridge.scenario` fixture backend; no live Host, no wall clock.
//
// Fixed build metadata: every developer surface reads `BuildInfo.current`,
// which reads `Bundle.main.infoDictionary` and would otherwise show the build
// time that `scripts/generate-project.sh` rewrites on every run. The fixture
// installs a one-time `Bundle.infoDictionary` override that merges the fixed
// `SnapshotFixtures.buildInfo` values (dev channel, fixed commit/branch/build
// time) over the host values, so baselines never depend on build metadata.
// This is test-target-only code in the bucket's owned fixture file.

import Foundation
import SwiftUI
import UIKit
import UserNotifications
import WhaleReinMobile

@testable import WhaleRein

// MARK: - Fixed build metadata injection

/// Injects `SnapshotFixtures.buildInfo` into `Bundle.main.infoDictionary` so
/// `BuildInfo.current` (and therefore every developer surface) is deterministic
/// across builds. The host dictionary is kept; only the build metadata keys are
/// replaced, so no unrelated bundle lookup changes.
enum SnapshotBuildInfo07 {
    /// Fixed keys from the shared fixture, not from the live Info.plist.
    static let fixedInfo: [String: Any] = [
        BuildInfo.Keys.channel: SnapshotFixtures.buildInfo.channel.rawValue,
        BuildInfo.Keys.version: SnapshotFixtures.buildInfo.version,
        BuildInfo.Keys.buildNumber: SnapshotFixtures.buildInfo.buildNumber,
        BuildInfo.Keys.gitCommit: SnapshotFixtures.buildInfo.gitCommit,
        BuildInfo.Keys.gitBranch: SnapshotFixtures.buildInfo.gitBranch,
        BuildInfo.Keys.buildTime: SnapshotFixtures.buildInfo.buildTime,
    ]

    private typealias InfoDictionaryIMP = @convention(c) (AnyObject, Selector) -> NSDictionary?

    private static var installed = false
    private static var originalIMP: InfoDictionaryIMP?

    static func install() {
        guard !installed else { return }
        installed = true
        let selector = NSSelectorFromString("infoDictionary")
        guard let method = class_getInstanceMethod(Bundle.self, selector),
              let replacement = class_getInstanceMethod(
                  Bundle.self, #selector(Bundle.snapshot07_infoDictionary)
              )
        else { return }
        // Keep the original IMP so the replacement never self-recurses.
        originalIMP = unsafeBitCast(
            method_getImplementation(method), to: InfoDictionaryIMP.self
        )
        method_exchangeImplementations(method, replacement)
    }

    fileprivate static func originalInfoDictionary(for bundle: Bundle) -> NSDictionary? {
        guard let originalIMP else { return nil }
        return originalIMP(bundle, NSSelectorFromString("infoDictionary"))
    }
}

extension Bundle {
    /// Installed as `infoDictionary` by `SnapshotBuildInfo07.install()`.
    @objc fileprivate func snapshot07_infoDictionary() -> NSDictionary? {
        let original = SnapshotBuildInfo07.originalInfoDictionary(for: self)
        guard self === Bundle.main else { return original }
        let base = (original as? [String: Any]) ?? [:]
        return (base.merging(SnapshotBuildInfo07.fixedInfo) { _, new in new }) as NSDictionary
    }
}

// MARK: - Bucket fixtures

@MainActor
enum SettingsBucketFixtures {
    static let fixedAppVersion = "0.1.0"
    /// Absolute, fixed app-data directory. It is rendered by the developer
    /// tools information section, so it must not contain a random component.
    static let dataDirectory = URL(
        fileURLWithPath: "/tmp/whalerein-snapshot-07", isDirectory: true
    )
    static let diagnosticsStagingDirectory = dataDirectory
        .appendingPathComponent("diagnostics", isDirectory: true)

    static let alertCanvas = CGSize(width: 393, height: 852)
    static let supportCanvas = CGSize(width: 393, height: 852)
    static let serviceCanvas = CGSize(width: 393, height: 852)
    static let deviceManagementCanvas = CGSize(width: 393, height: 852)
    static let diagnosticsCanvas = CGSize(width: 393, height: 852)
    static let developerToolsCanvas = CGSize(width: 393, height: 852)
    static let bootstrapCanvas = CGSize(width: 393, height: 620)
    static let buildSectionCanvas = CGSize(width: 393, height: 380)
    static let galleryCanvas = CGSize(width: 393, height: 852)
    static let showcaseCanvas = CGSize(width: 393, height: 1200)
    static let showcaseStreamingCanvas = CGSize(width: 393, height: 720)

    static let cloudAccount = CloudAccountProfile(
        accountId: "account-fixture-07",
        email: "operator@whalerein.test",
        issuer: "https://login.whalerein.test/oidc",
        subject: "subject-fixture-07",
        workspaceId: "workspace-fixture-07"
    )

    // MARK: - Preference storage

    /// The Preferences "Wrap code lines by default" toggle binds to
    /// `@AppStorage`, so every settings golden pins the backing default instead
    /// of inheriting whatever state the simulator happens to hold.
    static func installWrapCodeLinesDefault(_ enabled: Bool) {
        UserDefaults.standard.set(enabled, forKey: MarkdownPreferences.wrapCodeLinesKey)
    }

    static func removeWrapCodeLinesDefault() {
        UserDefaults.standard.removeObject(forKey: MarkdownPreferences.wrapCodeLinesKey)
    }

    /// Deterministic Core scenario bridge. `settings.baseline` and
    /// `diagnostics.baseline` are catalog presentation ids only (Core's
    /// scenario backend does not define them), so the conversation fixture is
    /// used: it is the paired, signed-in, one-Host scenario.
    static func scenarioBridge() throws -> AppStateBridge {
        try AppStateBridge.scenario("conversation.idle-ready")
    }

    static func hostRow(hostId: String, displayName: String, online: Bool) -> HostRow {
        HostRow(
            hostId: hostId,
            displayName: displayName,
            fingerprint: "A4:9F:12:C8:03:E1:7B:44",
            accessOrigin: "https://access.example.com/",
            online: online,
            protocolVersion: 1,
            agentCount: 1,
            summaryStale: false,
            connectionState: online ? "connected" : "offline",
            connection: online ? .connected : .offline,
            connectionCode: nil,
            authorityLost: false,
            connectionSinceUnixMs: UInt64(SnapshotFixtures.fixedNow.timeIntervalSince1970 * 1000),
            pairedLocally: true,
            inCloudDirectory: false
        )
    }

    static func applyHosts(_ bridge: AppStateBridge, hosts: [HostRow]) {
        guard let shell = bridge.shell else { return }
        var updated = shell
        updated.revision = shell.revision &+ 1_000
        updated.hosts = hosts
        bridge.apply(.shell(updated))
    }

    static func configurationStore(
        activeInstance: FixtureInstance = .standalone
    ) -> AppConfigurationStore {
        AppComposition.makeFixtureConfigurationStore(
            dataDirectory: dataDirectory,
            activeInstance: activeInstance
        )
    }

    static func serviceSelection(
        activeInstance: FixtureInstance,
        retryConfiguration: (() async -> Bool)? = nil
    ) -> ServiceSelectionContext {
        let store = configurationStore(activeInstance: activeInstance)
        return ServiceSelectionContext(
            configuration: store,
            activeInstance: store.activeInstance,
            actions: ServiceSelectionActions(
                switchToService: { _ in nil },
                enableLocal: { _ in nil },
                removeLocalCA: { nil }
            ),
            retryConfiguration: retryConfiguration,
            isFixture: false,
            exitFixture: nil
        )
    }

    static func missingConfigurationSelection() -> ServiceSelectionContext {
        ServiceSelectionContext(
            configuration: nil,
            activeInstance: nil,
            actions: ServiceSelectionActions(
                switchToService: { _ in nil },
                enableLocal: { _ in nil },
                removeLocalCA: { nil }
            ),
            retryConfiguration: nil,
            isFixture: false,
            exitFixture: nil
        )
    }

    // MARK: - Models

    static func settingsModel(bridge: AppStateBridge?) -> SettingsModel {
        SettingsModel(
            bridge: bridge,
            appVersion: fixedAppVersion,
            dataDirectory: dataDirectory,
            isStaging: false,
            isFixtureBacked: bridge != nil,
            onDeviceReset: {}
        )
    }

    static func diagnosticsModel(bridge: AppStateBridge?) -> DiagnosticsModel {
        DiagnosticsModel(
            bridge: bridge,
            appVersion: fixedAppVersion,
            stagingDirectory: diagnosticsStagingDirectory
        )
    }

    /// A diagnostics model whose initial load is held open for the snapshot
    /// window. `DiagnosticsView`'s own `.task` flips the model to `.loading`
    /// and then awaits the capture; this Debug seam keeps that await pending
    /// so the committed `idle-loading` golden is always the spinner frame
    /// instead of racing the asynchronous Core capture. The sheet's teardown
    /// cancels the sleep, so no task outlives the render.
    @MainActor
    static func diagnosticsLoadingModel() -> DiagnosticsModel {
        let model = diagnosticsModel(bridge: nil)
        model.captureOverride = { _ in
            try await Task.sleep(for: .seconds(60))
            throw ShellError(.unavailable)
        }
        return model
    }

    /// A deterministic, fully loaded diagnostics model built through the same
    /// Debug `DiagnosticsModel.captureOverride` seam as the loading fixture.
    /// The override replaces the bridge capture wholesale, so every fact the
    /// `loaded` frame renders is fixed here — capture time, app/Core/protocol
    /// versions, one synthetic Host label and an empty failure — instead of
    /// embedding Core's generated `source:<fingerprint>` revision, a real Host
    /// fingerprint, a pairing token or any captured message content. The seam
    /// compiles out of Release, so production always takes the bridge path.
    @MainActor
    static func diagnosticsLoadedModel() async -> DiagnosticsModel {
        let model = diagnosticsModel(bridge: nil)
        model.captureOverride = { _ in diagnosticsLoadedCapture }
        await model.load()
        return model
    }

    /// The exact synthetic capture the `diagnostics/loaded` golden renders.
    /// `text`/`bytes` mirror the summary facts but stay wholly synthetic; the
    /// full-report disclosure is collapsed, so they never enter the frame.
    static var diagnosticsLoadedCapture: DiagnosticsCapture {
        let text = """
            whalerein/diagnostics/v1
            source:fixture
            core:0.0.0-fixture
            protocol:1
            captured_at_unix_ms: 1767225600000
            host: host-fixture connected
            """
        return DiagnosticsCapture(
            text: text,
            bytes: Data(text.utf8),
            localHostRefs: [:],
            appVersion: fixedAppVersion,
            summary: DiagnosticsSummaryView(
                schema: "whalerein/diagnostics/v1",
                capturedAtUnixMs: 1_767_225_600_000,
                coreVersion: "0.0.0-fixture",
                protocolVersion: 1,
                address: nil,
                hosts: [
                    DiagnosticsSummaryHost(
                        label: "host-fixture",
                        connectionState: "connected"
                    )
                ],
                lastFailure: nil,
                redactionFields: ["host and device ids", "message content"],
                fieldNames: []
            )
        )
    }

    static func cloudModel(
        bridge: AppStateBridge,
        account: CloudAccountProfile?,
        logoutPending: Bool = false,
        isSigningOut: Bool = false
    ) -> CloudSignInModel {
        // Core owns the Cloud projection, so the fixture stages the exact
        // generated record the settings surface renders. The bridge parameter
        // stays so every settings fixture uses one signature; this model
        // performs no dispatch.
        bridge.cloudProjectionOverride = {
            OnboardingBucketFixtures.cloudSnapshot(
                phase: account == nil ? .signedOut : .signedIn,
                account: account,
                logoutPending: logoutPending
            )
        }
        let model = CloudSignInModel(
            bridge: bridge,
            fence: CloudSignInFence(instanceId: "cloud-production", activationGeneration: 0)
        )
        CloudModelTestSeam.stagePresentation(model, isSigningOut: isSigningOut)
        return model
    }

    // MARK: - Views

    /// Cloud-mode settings sheet. `account == nil` renders the signed-out
    /// account row; the sign-out section only exists while signed in.
    static func cloudSettingsScreen(
        account: CloudAccountProfile?,
        logoutPending: Bool = false,
        isSigningOut: Bool = false,
        hosts: [HostRow]? = nil,
        wrapCodeLines: Bool = false
    ) throws -> some View {
        SnapshotBuildInfo07.install()
        installWrapCodeLinesDefault(wrapCodeLines)
        let bridge = try scenarioBridge()
        if let hosts { applyHosts(bridge, hosts: hosts) }
        return SettingsView(
            settings: settingsModel(bridge: bridge),
            notifications: NotificationSettingsBucketFixtures.screenNotificationSettingsModel(),
            diagnostics: diagnosticsModel(bridge: bridge),
            account: nil,
            cloud: cloudModel(
                bridge: bridge,
                account: account,
                logoutPending: logoutPending,
                isSigningOut: isSigningOut
            ),
            serviceSelection: serviceSelection(activeInstance: .cloudProduction),
            appState: bridge,
        standaloneHosts: StandaloneHostsModel(bridge: bridge, hasCA: false),
            reasoningVisible: true,
            defaultRunningDelivery: .queue,
            setReasoningVisible: { _ in nil },
            setDefaultRunningDelivery: { _ in nil },
            onSignOutCloud: {},
            isStandalone: false,
            onAddHost: nil,
            onDeveloperTools: {}
        )
    }

    static func standaloneSettingsScreen(
        hosts: [HostRow],
        wrapCodeLines: Bool = false
    ) throws -> some View {
        SnapshotBuildInfo07.install()
        installWrapCodeLinesDefault(wrapCodeLines)
        let bridge = try scenarioBridge()
        applyHosts(bridge, hosts: hosts)
        return SettingsView(
            settings: settingsModel(bridge: bridge),
            notifications: NotificationSettingsBucketFixtures.screenNotificationSettingsModel(),
            diagnostics: diagnosticsModel(bridge: bridge),
            account: nil,
            cloud: nil,
            serviceSelection: serviceSelection(activeInstance: .standalone),
            appState: bridge,
        standaloneHosts: StandaloneHostsModel(bridge: bridge, hasCA: false),
            reasoningVisible: false,
            defaultRunningDelivery: .steer,
            setReasoningVisible: { _ in nil },
            setDefaultRunningDelivery: { _ in nil },
            onSignOutCloud: {},
            isStandalone: true,
            onAddHost: {},
            onDeveloperTools: {}
        )
    }

    /// The three child pages are normally pushed inside the settings sheet's
    /// NavigationStack; wrapping them here keeps the inline title in the frame.
    static func deviceManagementScreen(model: SettingsModel) -> some View {
        SnapshotBuildInfo07.install()
        return NavigationStack {
            SettingsDeviceManagementView(settings: model)
        }
    }

    static func serviceScreen(context: ServiceSelectionContext) -> some View {
        SnapshotBuildInfo07.install()
        return NavigationStack {
            SettingsServiceView(serviceSelection: context)
        }
    }

    static func supportScreen(settings: SettingsModel, bridge: AppStateBridge?) -> some View {
        SnapshotBuildInfo07.install()
        return NavigationStack {
            SettingsSupportView(
                diagnostics: diagnosticsModel(bridge: bridge),
                settings: settings
            )
        }
    }

    static func diagnosticsScreen(model: DiagnosticsModel) -> some View {
        SnapshotBuildInfo07.install()
        return DiagnosticsView(model: model)
    }

    // MARK: - Developer runtime

    /// A deterministic `AppRuntime` for the Debug developer sheets. The
    /// configuration store is in-memory and the runtime is built without a Core
    /// bridge on purpose: `SettingsModel.coreRevision` (rendered by the
    /// developer information section) would otherwise embed the generated
    /// `source:<fingerprint>` value, which changes with every source edit and
    /// would invalidate baselines. Without a bridge it is the fixed
    /// `unknown` placeholder.
    static func appRuntime(usesFixtures: Bool) throws -> AppRuntime {
        SnapshotBuildInfo07.install()
        let configuration = configurationStore(activeInstance: .standalone)
        let scenario = ScenarioCatalog.scenario(id: "settings.baseline") ?? .normal
        let environment = AppEnvironment(
            appVersion: fixedAppVersion,
            dataDirectory: dataDirectory,
            scenario: scenario,
            clock: FixedSnapshotClock(),
            uuid: { SnapshotFixtures.uuid(0) },
            configuration: configuration,
            activeInstance: configuration.activeInstance,
            usesFixtures: usesFixtures,
            bridgeFactory: { _ in throw BootstrapError.bridgeUnavailable(.unavailable) }
        )
        return AppRuntime(
            environment: environment,
            options: LaunchOptions(),
            bridge: nil,
            appLog: AppLog.shared
        )
    }

    static func developerToolsScreen(runtime: AppRuntime) -> some View {
        SnapshotBuildInfo07.install()
        return DeveloperToolsView(
            runtime: runtime,
            serviceSelection: runtime.serviceSelectionContext
        )
    }

    static func developerBuildSection(staging: Bool = false) -> some View {
        SnapshotBuildInfo07.install()
        return Form {
            DeveloperBuildSection(staging: staging)
        }
    }

    static func bootstrapDeveloperToolsScreen(
        runtime: AppRuntime?,
        canOpenApp: Bool = true,
        launchFailed: Bool = false
    ) -> some View {
        SnapshotBuildInfo07.install()
        return BootstrapDeveloperToolsView(
            selectScenario: runtime == nil ? nil : { _ in },
            isSelecting: false,
            isRetryingStartup: false,
            runtime: runtime,
            fixtureLaunchFailed: .constant(launchFailed),
            openApp: {},
            canOpenApp: canOpenApp
        )
    }

    // MARK: - State gallery

    static func stateGalleryContent(currentScenario: String?, isApplying: Bool) -> some View {
        SnapshotBuildInfo07.install()
        return StateGalleryContent(
            currentScenario: currentScenario,
            isApplying: isApplying,
            select: { _ in }
        )
    }

    // MARK: - StreamMarkdown showcase

    static func markdownShowcaseScreen() -> some View {
        SnapshotBuildInfo07.install()
        return StreamMarkdownShowcaseView()
    }

    /// Deterministic mid-stream content (the page's own streaming demo appends
    /// chunks on a timer, so the showcase page itself is only snapshotted at its
    /// pre-stream frame; this component renders the documented mid-stream state
    /// synchronously from the same sample).
    static func markdownShowcaseStreaming() -> some View {
        SnapshotBuildInfo07.install()
        return ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                Text("Simulated streaming session")
                    .font(.headline)
                StreamMarkdownView(
                    text: String(StreamMarkdownShowcaseSample.streamingSource.prefix(600)),
                    isStreaming: true,
                    configuration: StreamMarkdownShowcaseView.configuration
                )
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding()
        }
    }
}

// MARK: - Clock

struct FixedSnapshotClock: AppClock {
    var now: Date { SnapshotFixtures.fixedNow }
    func sleep(for duration: Duration) async throws {}
}

// MARK: - Synthetic filtered state gallery

/// `StateGalleryContent` keeps its search text in private `@State`, so the
/// search-filtered projection cannot be injected through an initializer. This
/// preview applies the view's own filter predicate to `ScenarioCatalog` with a
/// fixed query and renders the same row content, so the filtered layout is
/// still covered by a golden baseline. Default and applying states are
/// snapshotted from the real view.
struct StateGalleryFilteredPreview: View {
    let query: String

    private var groups: [(category: Scenario.Category, scenarios: [Scenario])] {
        let filtered = ScenarioCatalog.all.filter {
            $0.id.localizedCaseInsensitiveContains(query)
                || DeveloperText.scenarioTitle($0).localizedCaseInsensitiveContains(query)
                || DeveloperText.scenarioNotes($0).localizedCaseInsensitiveContains(query)
                || $0.title.localizedCaseInsensitiveContains(query)
                || $0.notes.localizedCaseInsensitiveContains(query)
        }
        return Scenario.Category.allCases.compactMap { category in
            let matches = filtered.filter { $0.category == category }
            return matches.isEmpty ? nil : (category, matches)
        }
    }

    var body: some View {
        NavigationStack {
            List {
                ForEach(groups, id: \.category) { group in
                    Section(DeveloperText.category(group.category)) {
                        ForEach(group.scenarios) { scenario in
                            VStack(alignment: .leading, spacing: 4) {
                                Text(DeveloperText.scenarioTitle(scenario))
                                    .font(.body.weight(.medium))
                                Text(scenario.id)
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                Text(DeveloperText.scenarioNotes(scenario))
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
            .searchable(text: .constant(query), prompt: Text(DeveloperText.searchScenarios))
            .navigationTitle(DeveloperText.galleryTitle)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Text("DEBUG")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}
