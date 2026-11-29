// Root: invitation while unpaired, otherwise the conversation root. Wide
// layouts keep a persistent Host/session sidebar beside the conversation;
// compact layouts keep the bottom-sheet switcher. Settings, diagnostics and
// manual pairing remain sheets.
//
// The root also owns the privacy shield and the blocking revocation and
// incompatible-Host states, so no stale conversation content or dead navigation
// is visible in those cases.

import SwiftUI

struct RootView: View {
    /// The shell injects its model and runtime directly; only the remaining
    /// feature views still read the environment while they migrate.
    let app: AppShellModel
    let runtime: AppRuntime
    @Environment(\.scenePhase) private var scenePhase
    @State private var availableWidth: CGFloat = 0
    #if DEBUG
    @State var opensDeveloperToolsAfterSettings = false
    #endif

    var body: some View {
        ZStack {
            content
            if app.isPrivacyShieldVisible {
                PrivacyShieldView()
                    .transition(.opacity)
                    .zIndex(1)
            }
        }
        // Presented sheets live in their own window, so they receive the same
        // flag through the environment and each sheet content shields itself.
        .environment(\.privacyShieldVisible, app.isPrivacyShieldVisible)
        .environment(\.runtimeDisplayContext, RuntimeDisplayContext(
            environment: app.activeInstance?.environment, isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        ))
        .modifier(FloatingDeveloperOverlay(bottomInset: 96) {
            if !app.isPrivacyShieldVisible { runtimeBanner }
        })
        .task {
            await runtime.start()
        }
        // The shell applies the shield and the rendering pause synchronously
        // inside this call, before the system can snapshot the app. No Task hop
        // may delay the inactive transition.
        .onChange(of: scenePhase, initial: true) { _, phase in
            runtime.scenePhaseDidChange(AppScenePhase(phase))
        }
        #if DEBUG
        .onChange(of: app.rootState) { _, _ in
            runtime.reconcileRestorationSelection(for: app)
        }
        #endif
        .sheet(isPresented: sheet(.settings), onDismiss: handleModalDismissal) {
            SettingsView(
                settings: app.settings,
                diagnostics: app.diagnostics,
                account: app.accountSettings,
                operations: app.operationRecovery,
                cloud: app.cloudSignIn,
                serviceSelection: serviceSelection,
                hostConnectivity: app.connectivity,
                reasoningVisible: app.reasoningVisible,
                setReasoningVisible: { app.setReasoningVisible($0) },
                onSignOutCloud: { Task { await app.signOutCloud() } },
                onAddHost: { app.openManualPairing() },
                onDeveloperTools: {
                    #if DEBUG
                    opensDeveloperToolsAfterSettings = true
                    app.dismissSheet()
                    #endif
                }
            )
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        .sheet(isPresented: sheet(.diagnostics), onDismiss: handleModalDismissal) {
            DiagnosticsView(model: app.diagnostics)
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
        }
        .sheet(isPresented: sheet(.invitation), onDismiss: handleModalDismissal) {
            NavigationStack {
                InvitationView(
                    pairing: app.pairing,
                    serviceSelection: serviceSelection,
                    isModal: true,
                    onDismiss: { app.dismissInvitationSheet() }
                )
            }
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        .sheet(isPresented: sheet(.sessionSwitcher), onDismiss: handleModalDismissal) {
            SessionSwitcherView(
                models: switcherModels,
                actions: switcherActions
            )
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        #if DEBUG
        .sheet(isPresented: Bindable(runtime.router).showsDeveloperTools, onDismiss: handleModalDismissal) {
            DeveloperToolsView(runtime: runtime, serviceSelection: serviceSelection)
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
        }
        .alert(Text(DeveloperText.fixtureError), isPresented: Bindable(runtime).scenarioTransitionFailed) {
            Button(L10n.commonDone.key, role: .cancel) { }
        }
        .alert(Text(DeveloperText.cleanupError), isPresented: Bindable(runtime).fixtureCleanupFailed) {
            Button(L10n.commonDone.key, role: .cancel) { }
        }
        .modifier(FixtureRestorationNotice(runtime: runtime))
        #endif
    }

    private var runtimeContextMarker: RuntimeContextMarker {
        RuntimeContextMarker(
            environment: app.activeInstance?.environment, isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        )
    }

    private var serviceSelection: ServiceSelectionContext {
        runtime.serviceSelectionContext
    }

    private var switcherModels: SessionSwitcherModels {
        SessionSwitcherModels(
            hosts: app.hostList,
            connectivity: app.connectivity,
            sessions: app.sessionList,
            management: app.sessionManagement,
            currentConversation: app.conversation.map {
                SessionContext(hostId: $0.hostId, sessionId: $0.sessionId)
            }
        )
    }

    private var switcherActions: SessionSwitcherActions {
        SessionSwitcherActions(
            refresh: { await app.refreshSwitcher() },
            selectHost: { await app.selectHostInSwitcher($0) },
            selectSession: { app.selectSessionInSwitcher($0) },
            openConversation: { app.openConversation(hostId: $0, session: $1) },
            addHost: { app.openManualPairing() },
            close: { app.dismissSheet() }
        )
    }

    /// Binds one route to a sheet presentation. Dismissing clears only the
    /// route that is currently presented.
    private func sheet(_ route: AppRoute) -> Binding<Bool> {
        Binding(
            get: { canPresentRootSheet(route) },
            set: { updateRootSheet(route, presented: $0) }
        )
    }

    @ViewBuilder
    private var content: some View {
        if app.isRevoked {
            RevokedDeviceView(app: app)
        } else if app.isPaired {
            pairedRoot
        } else if let cloud = app.cloudSignIn, !app.prefersInvitationAfterDeviceReset {
            // Cloud instances use the official hosted sign-in and computer
            // directory; the self-hosted invitation flow remains reachable
            // from the welcome surface. An explicit local forget/revoke
            // returns to the invitation flow so the reset is visible.
            CloudSignInRootView(
                cloud: cloud,
                serviceSelection: serviceSelection,
                connectivity: app.connectivity
            ) {
                app.openManualPairing()
            }
        } else {
            InvitationView(
                pairing: app.pairing,
                serviceSelection: serviceSelection,
                onDismiss: { app.dismissInvitationSheet() }
            )
        }
    }

    private var pairedRoot: some View {
        let showsSidebar = AdaptiveLayout.showsSidebar(width: availableWidth)

        return NavigationStack {
            Group {
                if showsSidebar {
                    HStack(spacing: 0) {
                        SessionSwitcherSidebar(
                            models: switcherModels,
                            actions: switcherActions
                        )
                            .frame(width: AdaptiveLayout.sidebarWidth)
                        Divider()
                        conversationContent
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                } else {
                    conversationContent
                }
            }
            .toolbar {
                    if !showsSidebar {
                        ToolbarItem(placement: .topBarLeading) {
                            Button {
                                app.showSessionSwitcher()
                            } label: {
                                Image(systemName: "sidebar.left")
                            }
                            .accessibilityLabel(L10n.switcherOpen.key)
                            .accessibilityIdentifier("conversation.switcher")
                        }
                    }
                    ToolbarItemGroup(placement: .topBarTrailing) {
                        Button {
                            runtime.router.present(.settings)
                        } label: {
                            Image(systemName: "gearshape")
                        }
                        .accessibilityLabel(L10n.hostsSettings.key)
                        .accessibilityIdentifier("conversation.settings")
                }
            }
        }
        .onGeometryChange(for: CGFloat.self) { proxy in
            proxy.size.width
        } action: { width in
            availableWidth = width
        }
    }

    @ViewBuilder
    private var conversationContent: some View {
        if let conversation = app.conversation {
            ConversationView(
                model: conversation,
                reasoningVisible: app.reasoningVisible,
                management: app.sessionManagement,
                isCached: app.isOfflineCached,
                isCurrent: { app.conversation === conversation }
            )
                // Selecting a different session replaces the conversation and
                // must not inherit the previous transcript's scroll position.
                .id(ObjectIdentifier(conversation))
        } else {
            ConversationRootPlaceholderView(app: app)
        }
    }
}

/// Opaque lock screen shown whenever the app is not active. It is rendered
/// during the inactive transition so the app-switcher snapshot never contains
/// conversation rows.
