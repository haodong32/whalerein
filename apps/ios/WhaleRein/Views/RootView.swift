// Root composition: selects one root surface (`RootSurfaceView`), owns the
// root-level chrome (scene task, watermark, fork banner, notices) and the
// router-driven sheets. Each surface and sheet lives in its own budgeted view
// file; the sequencing behind them lives in `RootFlowPresentation`.

import SwiftUI

struct RootView: View {
    let runtime: AppRuntime
    var onExitFixture: ((Bool) async -> Void)? = nil
    var app: AppRuntime { runtime }
    @Environment(\.scenePhase) private var scenePhase
    #if ENABLE_DEV_TOOLS
    @State var opensDeveloperToolsAfterSettings = false
    #endif

    /// Root-owned sheets live on the runtime so identity-loss transitions can
    /// dismiss them (a sheet's content carries identity-scoped session data).
    private var presentation: Bindable<RootPresentation> {
        Bindable(app.presentation)
    }

    private var flow: RootFlowPresentation {
        RootFlowPresentation(app: app)
    }

    var body: some View {
        // Read the runtime-owned sheet state so this root observes it: an
        // identity-loss transition clears the state, and the presented sheet
        // must be dismissed with the identity that opened it.
        let _ = app.presentation.management
        let _ = app.presentation.showsCreate
        RootSurfaceView(runtime: runtime)
        .environment(\.runtimeDisplayContext, RuntimeDisplayContext(
            environment: app.activeInstance?.environment, isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        ))
        .overlay(alignment: .top) {
            if app.presentation.forkingSessionId != nil {
                ForkProgressBannerView()
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .developerEnvironmentWatermark(EnvironmentWatermark.text(for: app))
        .animation(.snappy(duration: 0.2), value: app.presentation.forkingSessionId)
        .modifier(ForkFailureAlert(
            failure: presentation.forkFailure,
            onRetry: { failure in flow.startFork(hostId: failure.hostId, sessionId: failure.sessionId) },
            onRefresh: { Task { await flow.refreshSwitcher() } }
        ))
        .modifier(StandalonePairingSheetModifier(runtime: runtime))
        .modifier(AppNoticeAlert(runtime: runtime))
        .modifier(NotificationPermissionSheetModifier(runtime: runtime))
        .task {
            #if ENABLE_DEV_TOOLS
            runtime.exitFixtureHandler = onExitFixture
            #endif
            await runtime.start()
        }
        .onChange(of: scenePhase, initial: true) { _, phase in
            // The runtime owns the transition task and its background assertion.
            runtime.scenePhaseDidChange(AppScenePhase(phase))
        }
        .developerShake(runtime: runtime)
        .sheet(isPresented: sheet(.settings), onDismiss: handleModalDismissal) {
            settingsSheet
        }
        .sheet(item: presentation.management) { item in
            SessionDetailsSheetView(item: item, app: app)
        }
        .sheet(isPresented: presentation.showsCreate, onDismiss: {
            flow.dismissCreateSheet()
        }) {
            SessionCreateSheetView(app: app)
        }
        .sheet(isPresented: sheet(.diagnostics), onDismiss: handleModalDismissal) {
            DiagnosticsView(model: app.diagnostics)
                .modifier(RuntimeContextMarker(runtime: app))
        }
        #if ENABLE_DEV_TOOLS
        .sheet(isPresented: Bindable(runtime.router).showsDeveloperTools, onDismiss: handleModalDismissal) {
            DeveloperToolsView(
                runtime: runtime,
                serviceSelection: serviceSelection,
                onExitFixture: onExitFixture
            )
                .modifier(RuntimeContextMarker(runtime: app))
        }
        #if DEBUG
        .alert(Text(DeveloperText.fixtureError), isPresented: Bindable(runtime).scenarioTransitionFailed) {
            Button(L10n.commonDone.key, role: .cancel) { }
        }
        #endif
        #endif
    }

    /// Settings sheet. It forwards the ServiceSelectionContext so the service
    /// page can switch instances.
    private var settingsSheet: some View {
        SettingsView(
            settings: app.settings,
            notifications: app.notifications,
            diagnostics: app.diagnostics,
            account: app.accountSettings,
            cloud: app.cloudSignIn,
            serviceSelection: serviceSelection,
            appState: app.bridge,
            standaloneHosts: app.standaloneHosts,
            reasoningVisible: app.reasoningVisible,
            defaultRunningDelivery: app.defaultRunningDelivery,
            setReasoningVisible: { app.setReasoningVisible($0) },
            setDefaultRunningDelivery: { app.setDefaultRunningDelivery($0) },
            onSignOutCloud: { Task { await app.signOutCloud() } },
            isStandalone: app.activeInstance?.isStandalone == true,
            onAddHost: app.activeInstance?.isStandalone == true ? { app.openManualPairing() } : nil,
            onDeveloperTools: {
                #if ENABLE_DEV_TOOLS
                opensDeveloperToolsAfterSettings = true
                app.dismissSheet()
                #endif
            }
        )
        .id(app.activationGeneration)
        .modifier(RuntimeContextMarker(runtime: app))
    }

    private var serviceSelection: ServiceSelectionContext {
        runtime.serviceSelectionContext
    }

    private func canPresentRootSheet(_ route: AppRoute) -> Bool {
        #if ENABLE_DEV_TOOLS
        guard !runtime.router.bootstrapToolsPresented else { return false }
        #endif
        return runtime.router.presented == route
    }

    private func updateRootSheet(_ route: AppRoute, presented: Bool) {
        #if ENABLE_DEV_TOOLS
        guard !runtime.router.bootstrapToolsPresented else { return }
        #endif
        if !presented, runtime.router.presented == route {
            runtime.router.dismiss()
        }
    }

    private func sheet(_ route: AppRoute) -> Binding<Bool> {
        Binding(
            get: { canPresentRootSheet(route) },
            set: { updateRootSheet(route, presented: $0) }
        )
    }

    private func handleModalDismissal() {
        #if ENABLE_DEV_TOOLS
        let opensDeveloperTools = opensDeveloperToolsAfterSettings
        opensDeveloperToolsAfterSettings = false
        if opensDeveloperTools {
            runtime.router.showsDeveloperTools = true
        }
        #endif
    }

    private var developerStatusHidden: Bool {
        #if ENABLE_DEV_TOOLS
        runtime.hidesDeveloperStatus
        #else
        false
        #endif
    }
}
