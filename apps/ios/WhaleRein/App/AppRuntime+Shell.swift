// Shell lifecycle, navigation, switcher, pairing, and instance switching actions
// on AppRuntime.

import Foundation
import Network
import WhaleReinMobile

@MainActor
extension AppRuntime {
    func start() async {
        let generation = activationGeneration
        await launchRestore()
        guard generation == activationGeneration else { return }
        applyScenarioEntry()
        if let launchInterval {
            AppSignposts.endLaunch(launchInterval)
            self.launchInterval = nil
        }
        appLog.log(.info, .runtime, "app.launched")
    }

    private func applyScenarioEntry() {
        switch environment.scenario.entry {
        case .settings: router.present(.settings)
        case .diagnostics: router.present(.diagnostics)
        case .sessionSwitcher, .conversation, .invitation, .cloudSignIn, .serviceSelection: break
        }
    }

    /// Resolve the Host a cold launch should select. A Host auto-opened by the
    /// Cloud restore wins over the shell's stale last-session/default fallback;
    /// otherwise keep the established fallback order.
    static func launchHostSelection(
        autoOpenedHostId: String?,
        lastSessionHostId: String?,
        defaultHostId: String?,
        onlineHostIds: [String],
        firstHostId: String?
    ) -> String? {
        if let autoOpenedHostId, !autoOpenedHostId.isEmpty {
            return autoOpenedHostId
        }
        return lastSessionHostId ?? defaultHostId ?? onlineHostIds.first ?? firstHostId
    }

    func launchRestore() async {
        defer { didFinishLaunchRestore = true }
        let generation = activationGeneration
        var autoOpenedHostId: String?
        if let cloud = cloudSignIn {
            await cloud.restore()
            autoOpenedHostId = cloud.autoOpenedHostId
            guard generation == activationGeneration else { return }
        }
        if let bridge {
            try? await bridge.dispatch(.refreshShell)
            bridge.refresh(.shell)
            isPaired = bridge.shell?.auth == .paired
            let shell = bridge.shell
            selectedHostId = AppRuntime.launchHostSelection(
                autoOpenedHostId: autoOpenedHostId,
                lastSessionHostId: shell?.lastSession?.hostId,
                defaultHostId: shell?.defaultHost,
                onlineHostIds: shell?.hosts.filter(\.online).map(\.hostId) ?? [],
                firstHostId: shell?.hosts.first?.hostId
            )
            bridge.selectedHostId = selectedHostId
        }
        if isPaired {
            didFinishLaunchRestore = true
            await bootstrapConversation()
        }
    }

    func bootstrapConversation() async {
        let generation = activationGeneration
        guard isPaired, conversation == nil, !didBootstrap, bootstrappingGeneration != generation else { return }
        bootstrappingGeneration = generation
        rootState = .restoring
        defer {
            if bootstrappingGeneration == generation {
                bootstrappingGeneration = nil
            }
        }

        await bridge?.loadHosts()
        guard generation == activationGeneration, isPaired else { return }

        if bridge?.hostsLoadStatus == .failed, let code = bridge?.hostsLoadError {
            if code == .revoked {
                enterRevoked()
            } else if code == .protocolVersionIncompatible {
                rootState = .upgradeRequired(code)
            } else {
                rootState = .failed(code)
            }
            return
        }

        let hosts = bridge?.hosts ?? []
        guard !hosts.isEmpty else {
            rootState = .empty(.noHosts)
            return
        }

        bridge?.startHostMonitor(hostIds: hosts.map(\.hostId))
        let host: HostRow
        if case let .openSession(targetHostId, _, _) = pendingDeepLink,
           let matched = hosts.first(where: { $0.hostId == targetHostId }) {
            host = matched
        } else {
            host = hosts.first(where: { $0.hostId == selectedHostId })
                ?? hosts.first(where: { $0.hostId == bridge?.shell?.defaultHost })
                ?? hosts.first(where: { $0.online })
                ?? hosts[0]
        }
        selectedHostId = host.hostId
        bridge?.selectHost(host.hostId)

        await bridge?.loadSessions(hostId: host.hostId)
        guard generation == activationGeneration, isPaired else { return }
        if bridge?.sessionList?.displayState == .failed,
           let error = bridge?.sessionList?.error {
            let code = AppStateBridge.appErrorCode(error.code)
            if code == .revoked {
                enterRevoked()
            } else if code == .protocolVersionIncompatible {
                rootState = .upgradeRequired(code)
            } else {
                rootState = .failed(code)
            }
            return
        }

        let sessions = bridge?.sessionRows ?? []
        guard !sessions.isEmpty else {
            pendingDeepLink = nil
            rootState = .empty(.noSessions)
            return
        }
        didBootstrap = true
        if case let .openSession(targetHostId, targetSessionId, _) = pendingDeepLink {
            pendingDeepLink = nil
            if targetHostId == host.hostId,
               let target = sessions.first(where: { $0.sessionId == targetSessionId }) {
                openConversation(hostId: host.hostId, session: target)
                return
            }
        }
        if environment.scenario.entry == .sessionSwitcher {
            rootState = .ready
            return
        }
        if environment.usesFixtures {
            let restored = bridge?.shell?.lastSession
            let session = sessions.first(where: {
                restored?.hostId == host.hostId && $0.sessionId == restored?.sessionId
            }) ?? sessions[0]
            openConversation(hostId: host.hostId, session: session)
            return
        }
        // Smart cold-start restore (Policy A): resume the last conversation
        // directly only when it is still actively running or waiting for user
        // confirmation; otherwise land cleanly on the Main Workbench.
        if let restored = bridge?.shell?.lastSession,
           restored.hostId == host.hostId,
           let session = sessions.first(where: { $0.sessionId == restored.sessionId }),
           session.status == .running || session.status == .needsConfirmation {
            openConversation(hostId: host.hostId, session: session)
            return
        }
        rootState = .ready
    }

    /// Deep-link / push-notification entry point. Routes directly to the target
    /// host and session, overriding the default cold-start landing.
    func handleDeepLink(_ target: DeepLinkTarget) {
        pendingDeepLink = target
        guard isPaired else { return }
        switch target {
        case let .openSession(hostId, sessionId, _):
            Task {
                if selectedHostId != hostId {
                    await selectHostInSwitcher(hostId)
                } else if bridge?.sessionRows.isEmpty != false {
                    await bridge?.loadSessions(hostId: hostId)
                }
                if let row = bridge?.sessionRows.first(where: {
                    $0.hostId == hostId && $0.sessionId == sessionId
                }) {
                    pendingDeepLink = nil
                    openConversation(hostId: hostId, session: row)
                }
            }
        }
    }

    func retryLaunch() async {
        didBootstrap = false
        await bootstrapConversation()
    }

    @discardableResult
    func retryConfiguration() async -> Bool {
        guard !environment.usesFixtures, !isSwitchingInstance else {
            return environment.configuration != nil
        }
        let rootDir = environment.dataDirectory
        let config: AppConfigurationStore
        do {
            config = try AppComposition.makeConfigurationStore(dataDirectory: rootDir)
        } catch {
            appLog.log(
                .error,
                .runtime,
                "app.configuration.failed",
                fields: ["stage": "retry", "code": error.appErrorCode.rawValue]
            )
            return false
        }
        let active = config.activeInstance
        var newBridge: AppStateBridge?
        var nextBootstrapError: AppErrorCode?
        do {
            newBridge = try await environment.makeBridge(for: active)
        } catch {
            nextBootstrapError = error.appErrorCode
            appLog.log(
                .error,
                .runtime,
                "app.bridge.failed",
                fields: ["stage": "retry", "code": error.appErrorCode.rawValue]
            )
        }
        let options = self.options
        let diagnosticSink = CoreDiagnosticBridge(log: appLog)
        environment = AppEnvironment(
            appVersion: environment.appVersion,
            dataDirectory: rootDir,
            scenario: environment.scenario,
            clock: environment.clock,
            uuid: environment.uuid,
            configuration: config,
            activeInstance: active,
            usesFixtures: false,
            bridgeFactory: { instance in
                try await AppComposition.makeLiveBridge(
                    for: instance,
                    options: options,
                    diagnosticSink: diagnosticSink
                )
            }
        )
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        activationGeneration &+= 1
        bridge = newBridge
        bootstrapError = nextBootstrapError
        activeInstance = active
        dataDirectory = rootDir
        reasoningVisible = config.reasoningVisible
        defaultRunningDelivery = config.defaultRunningDelivery
        conversation = nil
        didBootstrap = false
        isPaired = newBridge?.shell?.auth == .paired
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        selectedHostId = newBridge?.shell?.lastSession?.hostId
            ?? newBridge?.shell?.defaultHost
        newBridge?.selectedHostId = selectedHostId
        pairing = PairingModel(bridge: newBridge)
        diagnostics = DiagnosticsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                in: rootDir,
                instanceId: active.id
            )
        )
        settings = SettingsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            dataDirectory: rootDir,
            isStaging: options.staging || active.environment == .staging,
            isFixtureBacked: false,
            onDeviceReset: {},
            appLog: appLog
        )
        accountSettings = newBridge != nil ? AccountSettingsModel(bridge: newBridge) : nil
        cloudSignIn = makeCloudSignIn(bridge: newBridge, instance: active)
        installCallbacks()
        await launchRestore()
        return true
    }

    func openConversation(hostId: String, session: SessionSummary) {
        bridge?.dataDirectory = AppStorageLocations.shellInstanceDirectory(
            for: activeInstance,
            rootDirectory: environment.dataDirectory,
            fileManager: fileManager
        )
        let next = ActiveConversation(
            hostId: hostId,
            sessionId: session.sessionId,
            title: session.title
        )
        let alreadyOpen = conversation?.hostId == hostId
            && conversation?.sessionId == session.sessionId
            && bridge?.openHostId == hostId
            && bridge?.openSessionId == session.sessionId
            && bridge?.conversation?.status != .failed
        conversation = next
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        isOfflineCached = (bridge?.sessionList?.showingCached ?? false) && bridge?.sessionHostId == hostId
        dismissSheet()
        rootState = .ready
        if !alreadyOpen {
            bridge?.startOpeningConversation(
                hostId: hostId,
                sessionId: session.sessionId,
                title: session.title
            )
        }
    }

    func closeConversation() {
        conversation = nil
        bridge?.closeConversation()
    }

    func refreshSwitcher() async {
        await bridge?.loadHosts()
        guard let hostId = selectedHostId ?? bridge?.hosts.first?.hostId else { return }
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        await bridge?.loadSessions(hostId: hostId)
        isOfflineCached = (bridge?.sessionList?.showingCached ?? false) && bridge?.sessionHostId == conversation?.hostId
    }

    func selectHostInSwitcher(_ hostId: String) async {
        guard isPaired, (bridge?.hosts ?? []).contains(where: { $0.hostId == hostId }) else { return }
        selectedHostId = hostId
        bridge?.selectHost(hostId)
        await bridge?.loadSessions(hostId: hostId)
    }

    func selectSessionInSwitcher(_ session: SessionSummary) {
        guard let hostId = selectedHostId ?? bridge?.sessionHostId, !hostId.isEmpty else { return }
        openConversation(hostId: hostId, session: session)
    }

    func finishPairing(hostId: String) {
        bridge?.closeConversation()
        conversation = nil
        isPaired = true
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        selectedHostId = hostId
        didBootstrap = false
        dismissSheet()
        Task { await bootstrapConversation() }
    }

    func deviceDidReset() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        pendingDeepLink = nil
        bridge?.selectedHostId = nil
        SessionCreateMemory.clearAll()
        isPaired = false
        isRevoked = false
        // A reset can only route into invitation pairing from Standalone. A
        // Cloud instance returns to the account welcome/directory root.
        prefersInvitationAfterDeviceReset = activeInstance?.isStandalone == true
        didBootstrap = false
        rootState = .restoring
        dismissSheet()
    }

    func cloudDidSignOut() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        pendingDeepLink = nil
        bridge?.selectedHostId = nil
        SessionCreateMemory.clearAll()
        isPaired = false
        isRevoked = false
        prefersInvitationAfterDeviceReset = false
        didBootstrap = false
        rootState = .restoring
        dismissSheet()
    }

    func enterRevoked() {
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        conversation = nil
        isRevoked = true
        dismissSheet()
    }

    func beginRepairAfterRevocation() {
        guard activeInstance?.isStandalone == true else { return }
        isRevoked = false
        isPaired = false
        prefersInvitationAfterDeviceReset = true
        dismissSheet()
    }

    func forgetAfterRevocation() async {
        try? await bridge?.forgetDevice()
        deviceDidReset()
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> AppErrorCode? {
        reasoningVisible = visible
        if let config = environment.configuration {
            do {
                _ = try config.setReasoningVisible(visible)
            } catch {
                return error.appErrorCode
            }
        }
        return nil
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> AppErrorCode? {
        let previous = defaultRunningDelivery
        defaultRunningDelivery = delivery
        if let config = environment.configuration {
            do {
                _ = try config.setDefaultRunningDelivery(delivery)
            } catch {
                defaultRunningDelivery = previous
                return error.appErrorCode
            }
        }
        return nil
    }

    func signOutCloud() async {
        await cloudSignIn?.signOut()
    }

    /// Invitation pairing exists only in Standalone mode. Cloud computers are
    /// authorized by signing in with the same account on the desktop Hub.
    func openManualPairing() {
        guard activeInstance?.isStandalone == true else {
            appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        router.present(.invitation)
    }

    /// Switch to the Standalone instance when needed, then open invitation
    /// pairing. The Cloud welcome page's secondary action uses this so the
    /// invitation sheet is never presented while a Cloud instance is active.
    @discardableResult
    func openStandalonePairing() async -> Bool {
        guard await ensureStandaloneForPairing() else { return false }
        presentInvitationIfNeeded()
        return true
    }

    /// Confirm the prompt raised for a Standalone invitation link that arrived
    /// in Cloud mode. The URL is consumed synchronously so the alert dismissal
    /// cannot race the switch; pairing is presented only after the switch
    /// succeeds.
    @discardableResult
    func confirmStandalonePairingLink() -> Task<Void, Never>? {
        guard let url = pendingStandalonePairingURL else { return nil }
        pendingStandalonePairingURL = nil
        isStandalonePairingPromptVisible = false
        return Task { [weak self] in
            guard let self else { return }
            guard await self.ensureStandaloneForPairing() else { return }
            self.presentInvitationIfNeeded()
            await self.pairing.handleOpenURL(url)
        }
    }

    private func ensureStandaloneForPairing() async -> Bool {
        standaloneSwitchError = nil
        if activeInstance?.isStandalone == true {
            return true
        }
        guard let standalone = standaloneServiceOption() else {
            standaloneSwitchError = .configuration
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        if let error = await switchToService(standalone) {
            standaloneSwitchError = error
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        guard activeInstance?.isStandalone == true else {
            standaloneSwitchError = .configuration
            appLog.log(.error, .pairing, "pairing.standaloneSwitchFailed")
            return false
        }
        return true
    }

    /// Dismiss the Cloud-mode switch prompt and discard the pending link.
    func cancelStandalonePairingLink() {
        setStandalonePairingPromptVisible(false)
    }

    /// Single setter for the switch prompt so any dismissal path, including a
    /// system dismissal that never runs Cancel, discards the stored link.
    func setStandalonePairingPromptVisible(_ visible: Bool) {
        isStandalonePairingPromptVisible = visible
        if !visible {
            pendingStandalonePairingURL = nil
        }
    }

    private func standaloneServiceOption() -> AppServiceOption? {
        serviceSelectionContext.options.first { $0.service == .standalone }
    }

    /// An unpaired Standalone instance renders `InvitationView` inline once the
    /// launch restore completes, so presenting the route as well would stack a
    /// second invitation surface. Before the restore finishes the root is still
    /// a spinner, so a link delivered during startup must still present the
    /// sheet or it would be dropped silently.
    private var showsInlineInvitation: Bool {
        didFinishLaunchRestore && !isPaired && cloudSignIn == nil
    }

    private func presentInvitationIfNeeded() {
        guard !showsInlineInvitation else { return }
        router.present(.invitation)
    }

    func dismissInvitationSheet() {
        if pairing.isBusy || pairing.prompt != nil {
            Task { await pairing.cancel() }
        }
        router.dismiss()
    }

    func dismissSheet() {
        router.dismiss()
    }

    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        scenePhase = phase
        scenePhaseGeneration &+= 1
        let generation = scenePhaseGeneration
        switch phase {
        case .inactive:
            isPrivacyShieldVisible = true
        case .background:
            isPrivacyShieldVisible = true
            wasBackgrounded = true
        case .active:
            isPrivacyShieldVisible = false
        }
        return Task { [weak self] in
            guard let self else { return }
            if phase == .background {
                await self.appLog.flushPending()
                guard self.scenePhase == .background, self.scenePhaseGeneration == generation else { return }
                self.bridge?.pauseConversation()
                self.bridge?.stopHostMonitor()
            } else if phase == .active, self.wasBackgrounded {
                self.wasBackgrounded = false
                guard self.scenePhase == .active, self.scenePhaseGeneration == generation else { return }
                if let bridge = self.bridge {
                    let hostIds = bridge.hosts.map(\.hostId)
                    if !hostIds.isEmpty {
                        bridge.startHostMonitor(hostIds: hostIds)
                    }
                    if self.conversation != nil {
                        await bridge.reconnectConversation()
                    } else if self.isPaired, let hostId = self.selectedHostId ?? bridge.hosts.first?.hostId {
                        await bridge.loadSessions(hostId: hostId)
                    }
                }
            }
        }
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await scenePhaseDidChange(phase).value
    }

    /// Observe iOS network path transitions (e.g. Wi-Fi <-> Cellular or offline
    /// recovery) so foreground WebSocket connections do not wait for keepalive timeout.
    func startNetworkPathMonitor() {
        guard pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let satisfied = path.status == .satisfied
            let signature = path.availableInterfaces
                .map { "\($0.type)" }
                .sorted()
                .joined(separator: ",")
            Task { @MainActor [weak self] in
                await self?.handleNetworkPathChange(
                    isSatisfied: satisfied,
                    interfaceSignature: signature
                )
            }
        }
        pathMonitor = monitor
        monitor.start(queue: DispatchQueue(label: "com.whalerein.ios.network-path"))
    }

    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        let nextSignature = isSatisfied ? interfaceSignature : "unsatisfied"
        defer { lastNetworkPathSignature = nextSignature }
        guard let previous = lastNetworkPathSignature,
              previous != nextSignature,
              isSatisfied,
              scenePhase == .active,
              let bridge else {
            return
        }
        let hostIds = bridge.hosts.map(\.hostId)
        if !hostIds.isEmpty {
            bridge.startHostMonitor(hostIds: hostIds)
        }
        if conversation != nil {
            await bridge.reconnectConversation()
        }
    }

    func handleOpenURL(_ url: URL) async {
        if CloudSignInModel.isCloudCallback(url) {
            await cloudSignIn?.receiveCallback(url)
            return
        }
        guard InvitationParser.isPairingRoute(url) else {
            appLog.log(.notice, .pairing, "pairing.nonPairingLinkIgnored")
            return
        }
        guard activeInstance?.isStandalone == true else {
            pendingStandalonePairingURL = url
            isStandalonePairingPromptVisible = true
            return
        }
        presentInvitationIfNeeded()
        await pairing.handleOpenURL(url)
    }

    // MARK: - Instance CA & Local configuration

    func enableLocal(pem: String) async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        do {
            _ = try config.enableLocal(pem: pem)
            return await switchInstance(id: "cloud-local")
        } catch {
            return error.appErrorCode
        }
    }

    func removeLocalCA() async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        do {
            _ = try config.removeCloudCA(instanceID: "cloud-local")
            if activeInstance?.id == "cloud-local" {
                return await switchInstance(id: "cloud-local")
            }
            return nil
        } catch {
            return error.appErrorCode
        }
    }

    func switchToService(_ option: AppServiceOption) async -> AppErrorCode? {
        guard let config = environment.configuration else { return .configuration }
        if option.kind == .createStaging {
            do {
                _ = try config.save(
                    AppInstanceInput(
                        id: option.id,
                        service: .cloud,
                        environment: .staging,
                        dataDirectory: "instances/\(option.id)/data",
                        standaloneCAPEM: nil
                    )
                )
            } catch {
                return error.appErrorCode
            }
        }
        return await switchInstance(id: option.id)
    }

    func switchInstance(id: String) async -> AppErrorCode? {
        guard !isSwitchingInstance,
              let config = environment.configuration,
              let target = config.instances.first(where: { $0.id == id }) else {
            return .unavailable
        }
        isSwitchingInstance = true
        defer { isSwitchingInstance = false }
        do {
            let newBridge = try await environment.makeBridge(for: target)
            _ = try config.activate(id: id)
            bridge?.closeConversation()
            bridge?.stopHostMonitor()
            activationGeneration &+= 1
            bridge = newBridge
            bootstrapError = nil
            activeInstance = target
            dataDirectory = target.dataDirectory
            conversation = nil
            didBootstrap = false
            isPaired = newBridge.shell?.auth == .paired
            isRevoked = false
            prefersInvitationAfterDeviceReset = false
            selectedHostId = newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
            defaultRunningDelivery = config.defaultRunningDelivery
            newBridge.selectedHostId = selectedHostId
            pairing = PairingModel(bridge: newBridge)
            diagnostics = DiagnosticsModel(
                bridge: newBridge,
                appVersion: environment.appVersion,
                stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                    in: environment.dataDirectory,
                    instanceId: target.id
                )
            )
            settings = SettingsModel(
                bridge: newBridge,
                appVersion: environment.appVersion,
                dataDirectory: target.dataDirectory,
                isStaging: options.staging || target.environment == .staging,
                isFixtureBacked: environment.usesFixtures,
                onDeviceReset: {},
                appLog: appLog
            )
            accountSettings = AccountSettingsModel(bridge: newBridge)
            cloudSignIn = makeCloudSignIn(bridge: newBridge, instance: target)
            installCallbacks()
            await launchRestore()
            return nil
        } catch {
            return error.appErrorCode
        }
    }

    func makeCloudSignIn(
        bridge: AppStateBridge?,
        instance: AppInstance?
    ) -> CloudSignInModel? {
        guard let bridge, let instance, instance.service == .cloud else {
            return nil
        }
        let instanceId = instance.id
        let generation = activationGeneration
        return CloudSignInModel(
            service: bridge,
            fence: CloudSignInFence(
                instanceId: instanceId,
                activationGeneration: generation
            ),
            fenceIsCurrent: { [weak self] in
                self?.activationGeneration == generation && self?.activeInstance?.id == instanceId
            }
        )
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        guard let newBridge = AppComposition.makeScenarioBridge(for: scenario) else {
            scenarioTransitionFailed = true
            return false
        }
        bridge?.closeConversation()
        bridge?.stopHostMonitor()
        activationGeneration &+= 1
        bridge = newBridge
        conversation = nil
        didBootstrap = false
        isPaired = newBridge.shell?.auth == .paired
        isRevoked = false
        selectedHostId = newBridge.shell?.lastSession?.hostId
            ?? newBridge.shell?.defaultHost
        newBridge.selectedHostId = selectedHostId
        pairing = PairingModel(bridge: newBridge)
        diagnostics = DiagnosticsModel(
            bridge: newBridge,
            appVersion: environment.appVersion,
            stagingDirectory: AppStorageLocations.diagnosticsStagingDirectory(
                in: environment.dataDirectory,
                instanceId: activeInstance?.id
            )
        )
        accountSettings = AccountSettingsModel(bridge: newBridge)
        installCallbacks()
        await start()
        return true
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        guard let exitFixtureHandler else {
            scenarioTransitionFailed = true
            return
        }
        await exitFixtureHandler(openDeveloperTools)
    }
    #endif
}
