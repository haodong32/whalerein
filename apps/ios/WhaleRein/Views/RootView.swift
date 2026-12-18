import SwiftUI

struct RootView: View {
    let runtime: AppRuntime
    var onExitFixture: ((Bool) async -> Void)? = nil
    var app: AppRuntime { runtime }
    @Environment(\.scenePhase) private var scenePhase
    @State private var selectedSessionId: String?
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    @State var showsCreate = false
    @State private var management: ConversationManagement?
    @State var forkingSessionId: String?
    @State var forkFailure: ForkFailure?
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
        .environment(\.privacyShieldVisible, app.isPrivacyShieldVisible)
        .environment(\.runtimeDisplayContext, RuntimeDisplayContext(
            environment: app.activeInstance?.environment, isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        ))
        .overlay(alignment: .top) {
            if forkingSessionId != nil {
                forkProgressBanner
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .animation(.snappy(duration: 0.2), value: forkingSessionId)
        .alert(
            L10nKey.conversationForkFailedTitle.string,
            isPresented: Binding(
                get: { forkFailure != nil },
                set: { if !$0 { forkFailure = nil } }
            ),
            presenting: forkFailure
        ) { failure in
            Button(L10nKey.commonRetry.string) {
                forkFailure = nil
                startFork(hostId: failure.hostId, sessionId: failure.sessionId)
            }
            Button(L10nKey.conversationForkRefresh.string) {
                forkFailure = nil
                Task { await app.refreshSwitcher() }
            }
            Button(L10nKey.commonClose.string, role: .cancel) {
                forkFailure = nil
            }
        } message: { failure in
            Text(verbatim: failure.message)
        }
        .modifier(StandalonePairingPromptModifier(runtime: runtime))
        .task {
            #if DEBUG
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
                    #if DEBUG
                    opensDeveloperToolsAfterSettings = true
                    app.dismissSheet()
                    #endif
                }
            )
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
        .sheet(item: $management) { item in
            if let bridge = app.bridge {
                Group {
                    switch item {
                    case .details(let hostId, let sessionId):
                        SessionDetailsView(
                            hostId: hostId,
                            sessionId: sessionId,
                            bridge: bridge,
                            cached: app.isOfflineCached
                        )
                    }
                }
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
            }
        }
        .sheet(isPresented: $showsCreate) {
            if let hostId = createTargetHostId,
               let bridge = app.bridge {
                SessionCreateView(
                    hostId: hostId,
                    bridge: bridge,
                    openConversation: { hostId, sessionId in
                        app.openConversation(hostId: hostId, sessionId: sessionId)
                    }
                )
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
            }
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
        #if DEBUG
        .sheet(isPresented: Bindable(runtime.router).showsDeveloperTools, onDismiss: handleModalDismissal) {
            DeveloperToolsView(
                runtime: runtime,
                serviceSelection: serviceSelection,
                onExitFixture: onExitFixture
            )
                .modifier(runtimeContextMarker)
                .privacyShield(app.isPrivacyShieldVisible)
        }
        .alert(Text(DeveloperText.fixtureError), isPresented: Bindable(runtime).scenarioTransitionFailed) {
            Button(L10n.commonDone.key, role: .cancel) { }
        }
        #endif
    }

    private var runtimeContextMarker: RuntimeContextMarker {
        RuntimeContextMarker(
            environment: app.activeInstance?.environment,
            isFixture: runtime.environment.usesFixtures,
            hidesDeveloperStatus: developerStatusHidden
        )
    }

    private var serviceSelection: ServiceSelectionContext {
        runtime.serviceSelectionContext
    }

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
        } else if app.bridge != nil && !app.didFinishLaunchRestore {
            VStack(spacing: 12) {
                WhaleReinMarkView(size: 40)
                ProgressView()
                Text(L10n.conversationRestoring.key).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if app.isPaired {
            pairedRoot
        } else if let cloud = app.cloudSignIn, !app.prefersInvitationAfterDeviceReset {
            CloudSignInRootView(
                cloud: cloud,
                serviceSelection: serviceSelection,
                appState: app.bridge
            ) {
                Task { await app.openStandalonePairing() }
            } onOpenDeveloperTools: {
                #if DEBUG
                runtime.router.showsDeveloperTools = true
                #endif
            }
        } else if app.bridge == nil, !app.prefersInvitationAfterDeviceReset {
            ContentUnavailableView {
                Label(
                    app.activeInstance?.service == .cloud ? L10n.cloudWelcomeTitle.key : L10n.appName.key,
                    systemImage: app.activeInstance?.service == .cloud ? "icloud.slash" : "exclamationmark.triangle"
                )
            } description: {
                Text(L10nKey.errorKey(for: app.bootstrapError ?? .configuration).key)
            } actions: {
                Button(L10n.commonRetry.key) {
                    Task { _ = await app.retryConfiguration() }
                }
                .accessibilityIdentifier("cloud.retry")
            }
            .accessibilityIdentifier("cloud.unavailable")
        } else {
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
                        app.openConversation(hostId: hostId, sessionId: sessionId)
                    },
                    onDetails: { management = .details(hostId: $0.hostId, sessionId: $0.sessionId) },
                    onFork: { startFork(hostId: $0.hostId, sessionId: $0.sessionId) },
                    onAddHost: app.activeInstance?.isStandalone == true ? { app.openManualPairing() } : nil,
                    onSettings: { app.router.present(.settings) }
                )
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
                    management = .details(hostId: active.hostId, sessionId: active.sessionId)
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
