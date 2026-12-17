// App entry point. Bootstraps the authoritative client document, builds the
// service for the committed instance, honors launch arguments, and injects the
// composition root.
//
// Legacy `preferences.json`/`core/` at the old app root are never read,
// migrated or deleted. New per-instance state lives under
// `Application Support/WhaleRein/client/instances/<id>/`.

import SwiftUI

@main
struct WhaleReinApp: App {
    @State private var runtime: AppRuntime?
    @State private var bootstrapTask: Task<AppRuntime?, Never>?
    @State private var pendingURLs: [URL] = []
    @State private var bootstrapGeneration: UInt64 = 0
    #if DEBUG
    @State private var showsBootstrapTools = false
    @State private var fixtureLaunchFailed = false
    @State private var isEnteringFixture = false
    @State private var isRetryingStartup = false
    @State private var bootstrapFailed = false
    #endif

    var body: some Scene {
        WindowGroup {
            Group {
                if let runtime {
                    RootView(runtime: runtime, onExitFixture: fixtureExitAction)
                        .environment(runtime)
                        .id(runtime.activationGeneration)
                        .modifier(DynamicTypeOverride(
                            enabled: runtime.options.largeText
                        ))
                } else {
                    VStack(spacing: 16) {
                        ProgressView()
                        #if DEBUG
                        Button {
                            showsBootstrapTools = true
                        } label: {
                            Label(DeveloperText.title, systemImage: "hammer")
                            Text("DEBUG").font(.caption.weight(.semibold))
                        }
                        .accessibilityIdentifier("developer.bootstrap")
                        #endif
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .task { await bootstrap() }
                }
            }
            .onOpenURL { url in
                pendingURLs.append(url)
                if let runtime, !runtime.environment.usesFixtures {
                    Task { await deliverPendingURLs(to: runtime) }
                }
            }
            .onChange(of: runtime?.environment.usesFixtures) { _, usesFixtures in
                if usesFixtures == false, let runtime {
                    Task { await deliverPendingURLs(to: runtime) }
                }
            }
            #if DEBUG
            .sheet(isPresented: $showsBootstrapTools, onDismiss: {
                runtime?.router.bootstrapToolsPresented = false
            }) {
                BootstrapDeveloperToolsView(
                    selectScenario: { scenario in Task { await enterFixtureFromBootstrap(scenario) } },
                    isSelecting: isEnteringFixture,
                    isRetryingStartup: isRetryingStartup,
                    runtime: runtime,
                    fixtureLaunchFailed: $fixtureLaunchFailed,
                    openApp: { Task { await openLiveFromBootstrap() } },
                    canOpenApp: bootstrapFailed
                )
                .modifier(RuntimeContextMarker(
                    environment: runtime?.activeInstance?.environment,
                    isFixture: runtime?.environment.usesFixtures ?? false,
                    hidesDeveloperStatus: runtime?.hidesDeveloperStatus ?? false
                ))
            }
            #endif
        }
    }

    private func bootstrap() async {
        guard runtime == nil else { return }
        let generation = bootstrapGeneration
        let task = bootstrapTask ?? Task { await AppRuntime.bootstrap() }
        bootstrapTask = task
        let result = await task.value
        guard runtime == nil, generation == bootstrapGeneration else { return }
        guard let startedRuntime = result else {
            bootstrapTask = nil
            #if DEBUG
            showsBootstrapTools = true
            fixtureLaunchFailed = true
            bootstrapFailed = true
            #endif
            return
        }
        #if DEBUG
        startedRuntime.router.bootstrapToolsPresented = showsBootstrapTools
        #endif
        runtime = startedRuntime
        bootstrapTask = nil
        if !startedRuntime.environment.usesFixtures {
            await deliverPendingURLs(to: startedRuntime)
        }
    }

    private func deliverPendingURLs(to runtime: AppRuntime) async {
        let urls = pendingURLs
        pendingURLs.removeAll()
        for (index, url) in urls.enumerated() {
            guard self.runtime === runtime, !runtime.environment.usesFixtures else {
                pendingURLs.insert(contentsOf: urls[index...], at: 0)
                return
            }
            await runtime.handleOpenURL(url)
        }
    }

    /// Release builds never enter a fixture, so the exit hook stays absent.
    private var fixtureExitAction: ((Bool) async -> Void)? {
        #if DEBUG
        return { openDeveloperTools in
            await exitFixtureToLive(openDeveloperTools: openDeveloperTools)
        }
        #else
        return nil
        #endif
    }

    #if DEBUG
    /// Rebuild the normal instance shell after a scenario session. The fixture
    /// runtime is replaced as a whole so no Core observation or fixture bridge
    /// survives the transition.
    private func exitFixtureToLive(openDeveloperTools: Bool) async {
        guard let current = runtime, current.environment.usesFixtures else { return }
        let arguments = liveArguments()
        guard let live = await AppRuntime.bootstrap(arguments: arguments) else {
            current.scenarioTransitionFailed = true
            return
        }
        current.bridge?.closeConversation()
        current.bridge?.stopHostMonitor()
        live.router.showsDeveloperTools = openDeveloperTools
        live.activationGeneration = current.activationGeneration &+ 1
        bootstrapGeneration &+= 1
        runtime = live
    }

    /// Preserve non-scenario launch options while dropping fixture selection.
    private func liveArguments() -> [String] {
        var result: [String] = []
        var skipNext = false
        for argument in CommandLine.arguments {
            if skipNext {
                skipNext = false
                continue
            }
            if argument == "-ui-scenario" {
                skipNext = true
                continue
            }
            if argument.hasPrefix("-ui-scenario=") { continue }
            result.append(argument)
        }
        return result
    }

    private func enterFixtureFromBootstrap(_ scenario: Scenario) async {
        guard !isEnteringFixture else { return }
        isEnteringFixture = true
        defer { isEnteringFixture = false }
        if let runtime {
            if await runtime.apply(scenario) {
                showsBootstrapTools = false
            } else {
                fixtureLaunchFailed = true
            }
            return
        }
        bootstrapGeneration &+= 1
        let generation = bootstrapGeneration
        bootstrapTask?.cancel()
        let task = Task { await AppRuntime.bootstrap(arguments: ["-ui-scenario", scenario.id]) }
        bootstrapTask = task
        let result = await task.value
        guard runtime == nil, generation == bootstrapGeneration else { return }
        guard let startedRuntime = result else {
            bootstrapTask = nil
            fixtureLaunchFailed = true
            bootstrapFailed = true
            return
        }
        startedRuntime.router.bootstrapToolsPresented = showsBootstrapTools
        runtime = startedRuntime
        bootstrapTask = nil
        showsBootstrapTools = false
    }

    private func openLiveFromBootstrap() async {
        guard runtime == nil, !isEnteringFixture, !isRetryingStartup else { return }
        isRetryingStartup = true
        defer { isRetryingStartup = false }
        bootstrapGeneration &+= 1
        let generation = bootstrapGeneration
        bootstrapTask?.cancel()
        let arguments = bootstrapFailed ? [] : CommandLine.arguments
        let task = Task { await AppRuntime.bootstrap(arguments: arguments) }
        bootstrapTask = task
        let result = await task.value
        guard runtime == nil, generation == bootstrapGeneration else { return }
        bootstrapTask = nil
        guard let startedRuntime = result else {
            fixtureLaunchFailed = true
            bootstrapFailed = true
            return
        }
        startedRuntime.router.bootstrapToolsPresented = showsBootstrapTools
        runtime = startedRuntime
        showsBootstrapTools = false
        await deliverPendingURLs(to: startedRuntime)
    }
    #endif
}

private struct DynamicTypeOverride: ViewModifier {
    let enabled: Bool

    func body(content: Content) -> some View {
        if enabled {
            content.dynamicTypeSize(.accessibility1)
        } else {
            content.dynamicTypeSize(.xSmall ... .accessibility5)
        }
    }
}
