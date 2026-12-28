// Process scene phase transitions and iOS network path observation for
// ``AppRuntime``. Scene transitions serialize background suspension and
// foreground resume behind the accepted phase; network path callbacks only
// record the newest signature and reconcile serially while active and resumed.

import Foundation
import Network
import WhaleReinMobile

@MainActor
final class SystemLifecycleCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    // MARK: - Scene lifecycle

    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        runtime.scenePhase = phase
        guard let transition = runtime.scene.accept(phase) else {
            return runtime.sceneTransitionTask ?? Task {}
        }
        let activation = runtime.activationGeneration
        let backgroundExecution = runtime.environment.backgroundExecution
        let assertion: BackgroundExecutionAssertion?
        if transition.phase == .background {
            switch backgroundExecution.beginBackgroundAssertion(
                name: "com.whalerein.ios.scene.background",
                expiration: { [weak self, weak runtime] in
                    guard let self, runtime != nil else { return }
                    self.backgroundAssertionDidExpire()
                }
            ) {
            case .granted(let granted):
                assertion = granted
            case .denied:
                runtime.appLog.log(
                    .notice,
                    .runtime,
                    "runtime.scene.background.denied",
                    fields: ["stage": "background", "outcome": "assertion_denied"]
                )
                assertion = nil
            }
        } else {
            assertion = nil
        }
        let previous = runtime.sceneTransitionTask
        let task = Task { [weak self, weak runtime] in
            defer {
                if let assertion {
                    backgroundExecution.endBackgroundAssertion(assertion)
                }
            }
            await previous?.value
            guard let self, let runtime, runtime.activationGeneration == activation else { return }
            await self.performSceneTransition(transition)
        }
        runtime.sceneTransitionTask = task
        return task
    }

    private func backgroundAssertionDidExpire() {
        runtime.appLog.log(
            .notice,
            .runtime,
            "runtime.scene.background.expired",
            fields: ["stage": "background", "outcome": "assertion_expired"]
        )
    }

    func performSceneTransition(_ transition: AppSceneLifecycle.Transition) async {
        switch transition.phase {
        case .inactive:
            break
        case .background:
            let activation = runtime.activationGeneration
            await runtime.appLog.flushPending()
            guard runtime.activationGeneration == activation else { return }
            let bridge = self.runtime.bridge
            await bridge?.pauseConversation()
            await bridge?.stopHostMonitorAndWait()
            await runtime.notificationsSceneDidLeaveForeground()
        case .active:
            if transition.resumesObservation {
                resumeAfterBackground(transition)
            }
            guard runtime.scene.isCurrent(transition) else { return }
            await reconcileDeferredNetworkPathChange()
            await runtime.notificationsSceneDidBecomeActive()
        }
    }

    private func resumeAfterBackground(_ transition: AppSceneLifecycle.Transition) {
        guard runtime.scene.isCurrent(transition) else { return }
        guard runtime.isPaired, !runtime.isRevoked else {
            completeBackgroundResume(transition)
            return
        }
        completeBackgroundResume(transition)
        guard runtime.scene.isCurrent(transition) else { return }
        #if DEBUG
        if let probe = runtime.sceneResumeProbe {
            Task { await probe() }
        }
        #endif
        runtime.bridge?.dispatchIgnoringFailure(.resume)
        openDeferredForegroundConversationIfNeeded()
    }

    private func openDeferredForegroundConversationIfNeeded() {
        guard let bridge = runtime.bridge, let active = runtime.deferredForegroundOpen else { return }
        runtime.deferredForegroundOpen = nil
        guard bridge.host(active.hostId) != nil else { return }
        let generation = runtime.activationGeneration
        Task { @MainActor [weak runtime] in
            guard let runtime, runtime.activationGeneration == generation else { return }
            await bridge.openConversation(
                hostId: active.hostId,
                sessionId: active.sessionId,
                title: active.title
            )
        }
    }

    private func completeBackgroundResume(_ transition: AppSceneLifecycle.Transition) {
        guard runtime.scene.isCurrent(transition) else { return }
        runtime.scene.observationDidResume()
    }

    func reconcileSceneAfterRuntimeReplacement(generation: UInt64) {
        guard runtime.activationGeneration == generation else { return }
        _ = runtime.scene.reconcileAfterRuntimeReplacement()
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await runtime.scenePhaseDidChange(phase).value
    }

    // MARK: - Network path

    func startNetworkPathMonitor() {
        guard runtime.pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak runtime] path in
            let satisfied = path.status == .satisfied
            let signature = path.availableInterfaces
                .map { "\($0.type)" }
                .sorted()
                .joined(separator: ",")
            Task { @MainActor [weak runtime] in
                await runtime?.handleNetworkPathChange(
                    isSatisfied: satisfied,
                    interfaceSignature: signature
                )
            }
        }
        runtime.pathMonitor = monitor
        monitor.start(queue: DispatchQueue(label: "com.whalerein.ios.network-path"))
    }

    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        let nextSignature = isSatisfied ? interfaceSignature : "unsatisfied"
        runtime.networkPathIntentEpoch &+= 1
        if runtime.lastNetworkPathSignature == nil,
           runtime.pendingNetworkPathSignature == nil,
           runtime.networkPathDrainTask == nil,
           runtime.scene.isActiveAndResumed {
            runtime.lastNetworkPathSignature = nextSignature
            return
        }
        runtime.pendingNetworkPathSignature = nextSignature
        guard runtime.networkPathDrainTask == nil else { return }
        await drainPendingNetworkPathChanges()
    }

    func reconcileDeferredNetworkPathChange() async {
        guard runtime.pendingNetworkPathSignature != nil || runtime.networkPathDrainTask != nil else { return }
        await drainPendingNetworkPathChanges()
    }

    private func drainPendingNetworkPathChanges() async {
        while runtime.scene.isActiveAndResumed,
              runtime.pendingNetworkPathSignature != nil || runtime.networkPathDrainTask != nil {
            if let running = runtime.networkPathDrainTask {
                await running.value
                if runtime.networkPathDrainTask == running {
                    runtime.networkPathDrainTask = nil
                }
                continue
            }
            let task = Task { [runtime] in
                await runtime.systemLifecycle.processPendingNetworkPathChanges()
            }
            runtime.networkPathDrainTask = task
            await task.value
            if runtime.networkPathDrainTask == task {
                runtime.networkPathDrainTask = nil
            }
        }
    }

    func processPendingNetworkPathChanges() async {
        while runtime.scene.isActiveAndResumed, let desired = runtime.pendingNetworkPathSignature {
            runtime.pendingNetworkPathSignature = nil
            let epoch = runtime.networkPathIntentEpoch
            let previous = runtime.lastNetworkPathSignature
            if desired == previous {
                runtime.lastNetworkPathSignature = desired
                continue
            }
            guard !runtime.isRevoked,
                  runtime.isPaired,
                  let bridge = runtime.bridge else {
                runtime.lastNetworkPathSignature = desired
                continue
            }
            if desired == "unsatisfied" {
                // Airplane mode or total signal loss: immediately move an open
                // conversation to `.reconnecting` instead of showing a stale
                // live badge until the next heartbeat timeout. Returning to a
                // satisfied path dispatches `.networkRestored`, which resumes it.
                if runtime.conversation != nil {
                    await bridge.pauseConversation()
                }
                runtime.lastNetworkPathSignature = desired
                continue
            }
            // `.networkRestored` wakes any backoff sleep, probes live sockets
            // with an immediate ping (3s pong budget), and resumes any paused
            // conversation — without tearing down a healthy WebSocket or
            // opening empty connections to offline sibling Hosts.
            bridge.dispatchIgnoringFailure(.networkRestored)
            if !bridge.isHostMonitorActive,
               let activeHostId = runtime.selectedHostId
                ?? bridge.shell?.activeHost
                ?? bridge.shell?.defaultHost
                ?? bridge.hosts.first?.hostId {
                bridge.startHostMonitor(hostIds: [activeHostId])
            }
            if runtime.conversation != nil {
                #if DEBUG
                if let probe = runtime.networkPathReconnectProbe {
                    await probe()
                }
                #endif
            }
            if runtime.networkPathIntentEpoch != epoch {
                if runtime.pendingNetworkPathSignature == desired {
                    runtime.pendingNetworkPathSignature = nil
                    runtime.lastNetworkPathSignature = desired
                }
                continue
            }
            runtime.lastNetworkPathSignature = desired
        }
    }
}

@MainActor
extension AppRuntime {
    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        systemLifecycle.scenePhaseDidChange(phase)
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await systemLifecycle.handleScenePhase(phase)
    }

    func startNetworkPathMonitor() {
        systemLifecycle.startNetworkPathMonitor()
    }

    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        await systemLifecycle.handleNetworkPathChange(
            isSatisfied: isSatisfied,
            interfaceSignature: interfaceSignature
        )
    }

    func reconcileDeferredNetworkPathChange() async {
        await systemLifecycle.reconcileDeferredNetworkPathChange()
    }
}
