// Activation replacement: configuration retry, instance switching, CA
// changes and fixture scenarios. Every path rebuilds the per-activation
// models and identity-scoped caches in the same order, and only replaces
// the persisted selection once the new bridge is usable.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class ActivationSwitchCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    func enableLocal(pem: String) async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
        do {
            _ = try config.enableLocal(pem: pem)
            return await runtime.switchInstance(id: "cloud-local")
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
    }

    func removeLocalCA() async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
        if runtime.activeInstance?.id == "cloud-local" {
            guard let target = config.instances.first(where: { $0.id != "cloud-local" }) else {
                return .configuration
            }
            if let code = await runtime.switchInstance(id: target.id) {
                return code
            }
        }
        do {
            _ = try config.removeCloudCA(instanceID: "cloud-local")
            return nil
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
    }

    func switchToService(_ option: AppServiceOption) async -> BootstrapError? {
        guard let config = runtime.environment.configuration else { return .configuration }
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
                return (error as? BootstrapError) ?? .configuration
            }
        }
        return await runtime.switchInstance(id: option.id)
    }

    /// Replacement installs a new activation. Notices, pending links and
    /// pairing prompts belong to the old one and must not survive the swap.
    /// Files, decoded pixels and cached message bodies belong to the identity
    /// that fetched them. On revocation, sign-out or device reset the instance's
    /// attachment tree, the process-wide image cache and the rendered markdown
    /// cache must not outlive that identity.
    func clearIdentityScopedFiles() {
        if let shellInstanceDirectory = runtime.bridge?.shellInstanceDirectory {
            let downloads = shellInstanceDirectory.appendingPathComponent(
                AppStorageLocations.attachmentsDirectoryName,
                isDirectory: true
            )
            try? FileManager.default.removeItem(at: downloads)
        }
        ImagePipeline.shared.purge()
        // Committed message bodies rendered by the markdown engine are user
        // content cached process-wide; they must not outlive the identity that
        // fetched them.
        StreamMarkdownEngine.purgeAll()
    }

    /// A cold launch with no signed-in Cloud account or paired Host cannot own
    /// attachment staging from an earlier identity (an account disabled or a
    /// session revoked while the app was not running, or a remote forget).
    /// Left in place, those staged files would outlive the identity that
    /// fetched them and be readable to a later identity on the same instance.
    /// Called after the authoritative shell refresh so `isPaired` reflects it.
    func clearUnownedIdentityFilesIfNeeded() {
        guard let shell = runtime.bridge?.shell else { return }
        let ownsIdentity: Bool
        if shell.serviceKind == .cloud {
            // `signedIn`/`paired` requires a retained app session; a retained
            // account also owns its files even if the shell is between states.
            ownsIdentity = shell.auth != .signedOut || shell.cloud.account != nil
        } else {
            ownsIdentity = shell.auth != .signedOut
        }
        guard !ownsIdentity else { return }
        clearIdentityScopedFiles()
    }

    func clearActivationScopedPresentation(preservingStandaloneFlow: Bool = false) {
        runtime.notice = nil
        // Root-owned sheets carry identity-scoped data and disappear with the
        // activation that opened them.
        runtime.presentation.dismissOwnedSheets(preservingStandalonePairing: preservingStandaloneFlow)
        if !preservingStandaloneFlow {
            runtime.standalonePairingRootError = nil
        }
        runtime.standaloneSwitchError = nil
        runtime.pendingDeepLink = nil
    }

    /// Switch the active instance. Core's `prepare` materializes the target
    /// instance config without changing `app.active_instance`, so a failed bridge
    /// open leaves the persisted selection and the running activation untouched.
    /// The selection is persisted only after a usable bridge exists.
    func switchInstance(
        id: String,
        preservingStandaloneFlow: Bool = false
    ) async -> BootstrapError? {
        guard !runtime.isSwitchingInstance,
              let config = runtime.environment.configuration,
              config.instances.contains(where: { $0.id == id }) else {
            return .bridgeUnavailable(.unavailable)
        }
        runtime.isSwitchingInstance = true
        defer { runtime.isSwitchingInstance = false }
        let lifecycle = runtime.lifecycleEpoch
        let target: AppInstance
        do {
            target = try config.prepare(instanceID: id)
        } catch {
            return (error as? BootstrapError) ?? .configuration
        }
        let newBridge: AppStateBridge
        do {
            newBridge = try await runtime.environment.makeBridge(for: target)
        } catch {
            // No write happened: the previous active instance is still selected.
            return (error as? BootstrapError) ?? .bridgeUnavailable(.internal)
        }
        guard lifecycle == runtime.lifecycleEpoch else { return .bridgeUnavailable(.cancelled) }
        do {
            _ = try config.activate(id: id)
        } catch {
            // Core's atomic write leaves the previous selection in place.
            return (error as? BootstrapError) ?? .configuration
        }
        if !preservingStandaloneFlow {
            // A user-initiated activation replacement drops the pairing container
            // with the identity it belonged to. The CA-reload path preserves it.
            runtime.discardStandalonePairingSession()
        }
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.activationGeneration &+= 1
        runtime.lifecycleEpoch &+= 1
        let generation = runtime.activationGeneration
        clearActivationScopedPresentation(preservingStandaloneFlow: preservingStandaloneFlow)
        // Rendered message bodies belong to the instance whose transcripts
        // produced them; a switch must not render them for the new instance.
        StreamMarkdownEngine.purgeAll()
        runtime.bridge = newBridge
        runtime.bootstrapError = nil
        runtime.activeInstance = target
        // The app-owned root, never Core's exclusive instance `data_dir`: this
        // value is only rendered as a developer path.
        runtime.dataDirectory = runtime.environment.dataDirectory
        runtime.didFinishLaunchRestore = false
        runtime.rootState = .restoring
        runtime.conversation = nil
        runtime.didBootstrap = false
        runtime.refreshPairedState()
        runtime.revokedOverride = nil
        runtime.prefersInvitationAfterDeviceReset = false
        runtime.applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        runtime.defaultRunningDelivery = config.defaultRunningDelivery
        runtime.forwardDefaultRunningDelivery()
        rebuildActivationModels(for: target, bridge: newBridge)
        await runtime.launchRestore()
        runtime.sceneLifecycle.reconcileSceneAfterRuntimeReplacement(generation: generation)
        return nil
    }

    /// Rebuild the six per-activation presentation models after the runtime
    /// replaced its bridge. Configuration retry, instance switch and fixture
    /// scenario application share this one path (a cold start uses the same
    /// `AppRuntime.makeActivationModels` builder) so their parameters cannot
    /// diverge again. Callers keep their own activation bookkeeping (generation
    /// bumps, root state, bootstrap flags); this helper owns only the models and
    /// their callbacks.
    func rebuildActivationModels(for instance: AppInstance?, bridge: AppStateBridge?) {
        let models = AppRuntime.makeActivationModels(
            instance: instance,
            bridge: bridge,
            environment: runtime.environment,
            options: runtime.options,
            appLog: runtime.appLog
        )
        runtime.diagnostics = models.diagnostics
        runtime.settings = models.settings
        runtime.standaloneHosts = models.standaloneHosts
        runtime.accountSettings = models.accountSettings
        runtime.cloudSignIn = runtime.makeCloudSignIn(bridge: bridge, instance: instance)
        runtime.installCallbacks()
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        guard let newBridge = AppComposition.makeScenarioBridge(for: scenario) else {
            runtime.scenarioTransitionFailed = true
            return false
        }
        runtime.bridge?.closeConversation()
        runtime.bridge?.stopHostMonitor()
        runtime.activationGeneration &+= 1
        runtime.lifecycleEpoch &+= 1
        let generation = runtime.activationGeneration
        clearActivationScopedPresentation()
        runtime.bridge = newBridge
        runtime.conversation = nil
        runtime.didBootstrap = false
        runtime.didFinishLaunchRestore = false
        runtime.rootState = .restoring
        runtime.refreshPairedState()
        runtime.revokedOverride = nil
        runtime.applySelectedHost(
            newBridge.shell?.landing.pairedActiveHostId
                ?? newBridge.shell?.lastSession?.hostId
                ?? newBridge.shell?.defaultHost
        )
        runtime.forwardDefaultRunningDelivery()
        rebuildActivationModels(for: runtime.activeInstance, bridge: newBridge)
        await runtime.start()
        runtime.sceneLifecycle.reconcileSceneAfterRuntimeReplacement(generation: generation)
        return true
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        guard let exitFixtureHandler = runtime.exitFixtureHandler else {
            runtime.scenarioTransitionFailed = true
            return
        }
        await exitFixtureHandler(openDeveloperTools)
    }
    #endif
}

@MainActor
extension AppRuntime {
    func enableLocal(pem: String) async -> BootstrapError? {
        return await activation.enableLocal(pem: pem)
    }

    func removeLocalCA() async -> BootstrapError? {
        return await activation.removeLocalCA()
    }

    func switchToService(_ option: AppServiceOption) async -> BootstrapError? {
        return await activation.switchToService(option)
    }

    func switchInstance(
        id: String,
        preservingStandaloneFlow: Bool = false
    ) async -> BootstrapError? {
        return await activation.switchInstance(id: id, preservingStandaloneFlow: preservingStandaloneFlow)
    }

    #if DEBUG
    @discardableResult
    func apply(_ scenario: Scenario) async -> Bool {
        return await activation.apply(scenario)
    }

    func exitFixture(openDeveloperTools: Bool = false) async {
        await activation.exitFixture(openDeveloperTools: openDeveloperTools)
    }
    #endif
}
