import SwiftUI

struct RootView: View {
    let runtime: AppRuntime
    var onExitFixture: ((Bool) async -> Void)? = nil
    var app: AppRuntime { runtime }
    @Environment(\.scenePhase) private var scenePhase
    @State private var selectedSessionId: String?
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    #if ENABLE_DEV_TOOLS
    @State var opensDeveloperToolsAfterSettings = false
    #endif

    /// Root-owned sheets live on the runtime so identity-loss transitions can
    /// dismiss them (a sheet's content carries identity-scoped session data).
    private var presentation: Bindable<RootPresentation> {
        Bindable(app.presentation)
    }

    /// Compatibility accessors: fork presentation is stored on the runtime so
    /// identity transitions and activation replacement can clear it.
    var forkingSessionId: String? {
        get { app.presentation.forkingSessionId }
        set { app.presentation.forkingSessionId = newValue }
    }

    var forkFailure: ForkFailure? {
        get { app.presentation.forkFailure }
        set { app.presentation.forkFailure = newValue }
    }

    var body: some View {
        // Read the runtime-owned sheet state so this root observes it: an
        // identity-loss transition clears the state, and the presented sheet
        // must be dismissed with the identity that opened it.
        let _ = app.presentation.management
        let _ = app.presentation.showsCreate
        ZStack {
            content
            if app.isPrivacyShieldVisible {
                PrivacyShieldView()
                    .transition(.opacity)
                    .zIndex(1)
            }
        }
        .environment(\.privacyShieldVisible, app.isPrivacyShieldVisible)
        .environment(\.runtimeDisplayContext, RuntimeDisplayContext(
            environment: app.activeInstance?.environment, isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        ))
        .overlay(alignment: .top) {
            if app.presentation.forkingSessionId != nil {
                forkProgressBanner
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .developerEnvironmentWatermark(environmentWatermarkText)
        .animation(.snappy(duration: 0.2), value: app.presentation.forkingSessionId)
        .modifier(ForkFailureAlert(
            failure: presentation.forkFailure,
            onRetry: { failure in startFork(hostId: failure.hostId, sessionId: failure.sessionId) },
            onRefresh: { Task { await app.refreshSwitcher() } }
        ))
        .modifier(StandalonePairingPromptModifier(runtime: runtime))
        .modifier(AppNoticeAlert(runtime: runtime))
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
        .onChange(of: app.conversation) { _, active in
            selectedSessionId = active.map { "\($0.hostId)/\($0.sessionId)" }
        }
        .modifier(HostListReconciliationModifier(runtime: app))
        .onChange(of: selectedSessionId) { _, value in
            guard let value else {
                if app.conversation != nil {
                    app.closeConversation()
                }
                return
            }
            guard value != currentScopedId,
                  let row = app.bridge?.sessionRows.first(where: { "\($0.hostId)/\($0.sessionId)" == value })
            else { return }
            app.openConversation(hostId: row.hostId, session: row)
        }
        .sheet(isPresented: sheet(.settings), onDismiss: handleModalDismissal) {
            SettingsView(
                settings: app.settings,
                diagnostics: app.diagnostics,
                account: app.accountSettings,
                cloud: app.cloudSignIn,
                serviceSelection: serviceSelection,
                appState: app.bridge,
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
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        .sheet(item: presentation.management) { item in
            ownedDetailsSheet(item)
        }
        .sheet(isPresented: presentation.showsCreate, onDismiss: {
            app.presentation.createHostId = nil
        }) {
            ownedCreateSheet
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
                    isModal: true,
                    onDismiss: { app.dismissInvitationSheet() }
                )
            }
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        #if ENABLE_DEV_TOOLS
        .sheet(isPresented: Bindable(runtime.router).showsDeveloperTools, onDismiss: handleModalDismissal) {
            DeveloperToolsView(
                runtime: runtime,
                serviceSelection: serviceSelection,
                onExitFixture: onExitFixture
            )
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
        }
        #if DEBUG
        .alert(Text(DeveloperText.fixtureError), isPresented: Bindable(runtime).scenarioTransitionFailed) {
            Button(L10n.commonDone.key, role: .cancel) { }
        }
        #endif
        #endif
    }

    @ViewBuilder
    private var content: some View {
        switch app.rootContent {
        case .revoked:
            RevokedDeviceView(app: app)
        case .upgradeRequired:
            ConversationRootPlaceholderView(app: app)
        case .restoring:
            VStack(spacing: 12) {
                WhaleReinMarkView(size: 40)
                ProgressView()
                Text(L10n.conversationRestoring.key).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .paired:
            pairedRoot
        case .cloudSignIn:
            if let cloud = app.cloudSignIn {
                CloudSignInRootView(
                    cloud: cloud,
                    serviceSelection: serviceSelection,
                    appState: app.bridge
                ) {
                    Task { await app.openStandalonePairing() }
                } onOpenDeveloperTools: {
                    #if ENABLE_DEV_TOOLS
                    runtime.router.showsDeveloperTools = true
                    #endif
                }
            }
        case .keychainLocked:
            KeychainLockedView(app: app)
        case .unavailable(let code):
            ContentUnavailableView {
                Label(
                    app.activeInstance?.service == .cloud ? L10n.cloudWelcomeTitle.key : L10n.appName.key,
                    systemImage: app.activeInstance?.service == .cloud ? "icloud.slash" : "exclamationmark.triangle"
                )
            } description: {
                Text(L10nKey.errorKey(for: code).key)
            } actions: {
                Button(L10n.commonRetry.key) {
                    Task { _ = await app.retryConfiguration() }
                }
                .accessibilityIdentifier("cloud.retry")
            }
            .accessibilityIdentifier("cloud.unavailable")
        case .invitation:
            InvitationView(
                pairing: app.pairing,
                onDismiss: { app.dismissInvitationSheet() }
            )
        }
    }

    private var pairedRoot: some View {
        NavigationSplitView(columnVisibility: $columnVisibility) {
            if let bridge = app.bridge {
                SessionListView(
                    bridge: bridge,
                    cloud: app.cloudSignIn,
                    selectedId: $selectedSessionId,
                    currentSession: app.conversation.map {
                        SessionContext(hostId: $0.hostId, sessionId: $0.sessionId)
                    },
                    onRefresh: { await app.refreshSwitcher() },
                    onSelectHost: { await app.selectHostInSwitcher($0) },
                    onSelect: { app.openConversation(hostId: $0.hostId, session: $0) },
                    onOpenSession: { hostId, sessionId in
                        guard app.isPaired, !app.isAccessBlocked else { return }
                        app.openConversation(hostId: hostId, sessionId: sessionId)
                    },
                    onDetails: {
                        app.presentation.management = .details(
                            hostId: $0.hostId,
                            sessionId: $0.sessionId
                        )
                    },
                    onFork: { startFork(hostId: $0.hostId, sessionId: $0.sessionId) },
                    onAddHost: app.activeInstance?.isStandalone == true ? { app.openManualPairing() } : nil,
                    onSettings: { app.router.present(.settings) },
                    onRetainedCreate: { hostId, sessionId in
                        guard app.isPaired, !app.isAccessBlocked else { return }
                        app.presentNotice(
                            .sessionCreated(hostId: hostId, sessionId: sessionId, title: "")
                        )
                    },
                    createLifecycle: currentCreateLifecycle,
                    createLifecycleIsCurrent: { lifecycle in
                        createLifecycleIsCurrent(lifecycle)
                    }
                )
                .id(app.activationGeneration)
            }
        } detail: {
            conversationContent
                .toolbar { conversationToolbar }
        }
        .navigationSplitViewStyle(.balanced)
        .onAppear {
            if let active = app.conversation {
                selectedSessionId = "\(active.hostId)/\(active.sessionId)"
            }
        }
    }

    @ViewBuilder
    private var conversationContent: some View {
        if let active = app.conversation, let bridge = app.bridge {
            ConversationView(
                bridge: bridge,
                hostId: active.hostId,
                sessionId: active.sessionId,
                sessionTitle: active.title,
                reasoningVisible: app.reasoningVisible,
                defaultRunningDelivery: app.defaultRunningDelivery,
                isCached: app.isOfflineCached,
                onToggleReasoning: { app.setReasoningVisible(!app.reasoningVisible) },
                onShowDetails: {
                    app.presentation.management = .details(
                        hostId: active.hostId,
                        sessionId: active.sessionId
                    )
                },
                onFork: {
                    startFork(hostId: active.hostId, sessionId: active.sessionId)
                }
            )
            .id(active)
        } else {
            ConversationRootPlaceholderView(app: app)
        }
    }

}
