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
    /// Short-trip grace before the background transport is closed. Injectable
    /// so tests can observe the window boundary without waiting 15 seconds.
    var backgroundDisconnectGrace: Duration = .seconds(15)
    /// Sleep handle for the active grace window. Cancelling only this handle
    /// wakes `backgroundDisconnectTask` to tear down immediately while keeping
    /// the UIKit background assertion alive until `stopHostMonitorAndWait`
    /// settles.
    private var backgroundGraceSleepTask: Task<Void, Never>?
    /// Set when iOS fires the expiration handler before the grace task starts
    /// sleeping, so the task skips straight to `stopHostMonitorAndWait` without
    /// releasing the assertion prematurely.
    private var backgroundAssertionExpired = false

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
        // Re-entering the foreground cancels the pending teardown synchronously,
        // before the ordered resume is even queued, so a short trip back never
        // destroys the live WebSocket.
        if transition.phase != .background {
            backgroundAssertionExpired = false
            backgroundGraceSleepTask?.cancel()
            backgroundGraceSleepTask = nil
            runtime.backgroundDisconnectTask?.cancel()
            runtime.backgroundDisconnectTask = nil
        }
        let previous = runtime.sceneTransitionTask
        let task = Task { [weak self, weak runtime] in
            defer {
                // A runtime replacement fences the ordered transition; the
                // independent grace window must not keep an assertion (or a
                // teardown) alive against the replacement.
                if let runtime, runtime.activationGeneration != activation {
                    runtime.backgroundDisconnectTask?.cancel()
                }
            }
            await previous?.value
            guard let self, let runtime, runtime.activationGeneration == activation else { return }
            await self.performSceneTransition(transition)
        }
        runtime.sceneTransitionTask = task
        if transition.phase == .background {
            scheduleBackgroundDisconnect(
                assertion: assertion,
                activation: activation,
                generation: transition.generation,
                transitionTask: task,
                backgroundExecution: backgroundExecution
            )
        }
        return task
    }

    /// Keep the transport alive for a short background trip.
    ///
    /// This task is deliberately independent of `sceneTransitionTask`: the
    /// ordered transition must finish in milliseconds, while this one may sleep
    /// for the whole grace window. It owns the UIKit assertion that keeps the
    /// process runnable long enough to close the socket cleanly when the window
    /// expires.
    private func scheduleBackgroundDisconnect(
        assertion: BackgroundExecutionAssertion?,
        activation: UInt64,
        generation: UInt64,
        transitionTask: Task<Void, Never>,
        backgroundExecution: any BackgroundExecutionProviding
    ) {
        backgroundAssertionExpired = false
        backgroundGraceSleepTask?.cancel()
        backgroundGraceSleepTask = nil
        runtime.backgroundDisconnectTask?.cancel()
        let delay = assertion == nil ? Duration.zero : backgroundDisconnectGrace
        let task = Task { [weak self, weak runtime] in
            defer {
                if let assertion {
                    backgroundExecution.endBackgroundAssertion(assertion)
                }
            }
            if delay > .zero, self?.backgroundAssertionExpired != true {
                let sleepTask = Task<Void, Never> {
                    _ = try? await Task.sleep(for: delay)
                }
                self?.backgroundGraceSleepTask = sleepTask
                await withTaskCancellationHandler {
                    await sleepTask.value
                } onCancel: {
                    sleepTask.cancel()
                }
                if self?.backgroundGraceSleepTask == sleepTask {
                    self?.backgroundGraceSleepTask = nil
                }
            }
            guard !Task.isCancelled,
                  let self,
                  let runtime,
                  runtime.activationGeneration == activation,
                  runtime.scene.generation == generation,
                  runtime.scene.phase != .active
            else { return }
            await transitionTask.value
            guard !Task.isCancelled,
                  runtime.activationGeneration == activation,
                  runtime.scene.generation == generation,
                  runtime.scene.phase != .active
            else { return }
            await runtime.bridge?.stopHostMonitorAndWait()
            if self.runtime.scene.generation == generation {
                self.runtime.backgroundDisconnectTask = nil
            }
        }
        runtime.backgroundDisconnectTask = task
    }

    private func backgroundAssertionDidExpire() {
        runtime.appLog.log(
            .notice,
            .runtime,
            "runtime.scene.background.expired",
            fields: ["stage": "background", "outcome": "assertion_expired"]
        )
        // The OS is about to suspend the process. Wake the grace sleep without
        // cancelling `backgroundDisconnectTask` so `stopHostMonitorAndWait`
        // runs to completion BEFORE the task's `defer` ends the UIKit
        // background assertion.
        backgroundAssertionExpired = true
        if let sleepTask = backgroundGraceSleepTask {
            backgroundGraceSleepTask = nil
            sleepTask.cancel()
        } else if runtime.backgroundDisconnectTask == nil {
            let activation = runtime.activationGeneration
            let shouldDisconnect = runtime.scene.phase != .active
            Task { @MainActor [weak runtime] in
                guard let runtime,
                      shouldDisconnect,
                      runtime.activationGeneration == activation
                else { return }
                await runtime.bridge?.stopHostMonitorAndWait()
            }
        }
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
