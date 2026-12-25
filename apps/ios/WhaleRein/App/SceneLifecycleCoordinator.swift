// Scene phase transitions and the ordered background/foreground work
// they own. Transitions are serialized behind the accepted phase and
// fenced by the activation generation, so a stale notification cannot
// suspend or resume a replaced activation.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class SceneLifecycleCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        runtime.scenePhase = phase
        guard let transition = runtime.scene.accept(phase) else {
            // A duplicate notification must not run any side effect twice.
            // The pending transition keeps owning its work.
            return runtime.sceneTransitionTask ?? Task {}
        }
        let activation = runtime.activationGeneration
        let backgroundExecution = runtime.environment.backgroundExecution
        // Request the bounded OS assertion synchronously, before any await, so
        // the serialized suspension work is covered even though the returned
        // task is not retained by the view.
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
                // iOS refused a bounded window, so no assertion and no
                // expiration handler exist. Record the denial so a suspension
                // without the usual teardown guarantee is diagnosable; the
                // ordered teardown below still runs on a best-effort basis.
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
            // Serialize transitions: the async half of an older notification
            // completes before the next accepted one starts.
            await previous?.value
            guard let self, let runtime, runtime.activationGeneration == activation else { return }
            await self.performSceneTransition(transition)
        }
        runtime.sceneTransitionTask = task
        return task
    }

    /// OS ran out the background assertion window. The provider has already
    /// ended the assertion; the ordered work may still settle if the process
    /// gets more time, but the runtime does not claim durability beyond the
    /// window and records the overrun in the redacted app log.
    private func backgroundAssertionDidExpire() {
        runtime.appLog.log(
            .notice,
            .runtime,
            "runtime.scene.background.expired",
            fields: ["stage": "background", "outcome": "assertion_expired"]
        )
    }

    /// Async half of one accepted transition. Background suspension always
    /// runs inside the bounded background assertion, even when a newer
    /// notification superseded it, because losing the draft flush or leaving
    /// the watch running would weaken the suspension guarantee. The assertion
    /// window is bounded by iOS; expiration ends it and may suspend the process
    /// before a 60-second Core dispatch settles. A foreground resume is only
    /// started by the newest transition.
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
        case .active:
            if transition.resumesObservation {
                resumeAfterBackground(transition)
            }
            // A path change received while inactive or while the resume
            // reconnect was in flight was recorded, not consumed. Replay it
            // once the active resume has settled (or immediately for
            // an inactive -> active transition, which has no resume step).
            guard runtime.scene.isCurrent(transition) else { return }
            await runtime.reconcileDeferredNetworkPathChange()
        }
    }

    /// One foreground resume. It is a silent background reconnect: the scene is
    /// marked resumed immediately and Core's `Resume` action restarts the Host
    /// monitor, reloads the current Host's sessions and reattaches the paused
    /// conversation without a blocking read. The shell only opens a conversation
    /// itself when a runtime replacement happened while the scene was suspended,
    /// because that replacement's Core has no paused conversation.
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

    /// Open the conversation whose watch a runtime replacement deferred while
    /// the scene was suspended.
    ///
    /// Core now owns the normal background-pause reconnect, so this only covers
    /// the replacement case: the new Core started with no paused conversation and
    /// the shell remembered the conversation it could not start watching yet.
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

    /// Ends one background suspension, but only while this transition is still
    /// the newest. A newer background or inactive notification keeps the
    /// observation suspended for its own resume.
    private func completeBackgroundResume(_ transition: AppSceneLifecycle.Transition) {
        guard runtime.scene.isCurrent(transition) else { return }
        runtime.scene.observationDidResume()
    }

    /// A replacement has already run launch restore against its new bridge,
    /// which is the resume for that generation. Resolve a foreground resume
    /// queued for the old runtime so the scene does not stay suspended until
    /// another background-to-active cycle. A newer replacement owns its own
    /// reconciliation.
    func reconcileSceneAfterRuntimeReplacement(generation: UInt64) {
        guard runtime.activationGeneration == generation else { return }
        _ = runtime.scene.reconcileAfterRuntimeReplacement()
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await runtime.scenePhaseDidChange(phase).value
    }
}

@MainActor
extension AppRuntime {
    @discardableResult
    func scenePhaseDidChange(_ phase: AppScenePhase) -> Task<Void, Never> {
        return sceneLifecycle.scenePhaseDidChange(phase)
    }

    func handleScenePhase(_ phase: AppScenePhase) async {
        await sceneLifecycle.handleScenePhase(phase)
    }
}
