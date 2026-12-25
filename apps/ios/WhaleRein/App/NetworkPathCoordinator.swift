// Network path observation and the single MainActor drain that
// reconciles path intents. Callbacks only record the newest signature;
// reconnects run serially through Core's idempotent `networkRestored`.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class NetworkPathCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    /// Observe iOS network path transitions (e.g. Wi-Fi <-> Cellular or offline
    /// recovery) so foreground WebSocket connections do not wait for keepalive
    /// timeout. The scene lifecycle owns suspension and resume, so callbacks
    /// only record the newest desired path; reconnects run while the scene is
    /// active and resumed, and a change deferred by an inactive scene or an
    /// in-flight resume is replayed when observation becomes active again.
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

    /// Handle one path update. Callbacks only record the newest desired
    /// signature and intent epoch; a single MainActor drain reconciles it, so
    /// overlapping callbacks cannot commit signatures out of order.
    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        let nextSignature = isSatisfied ? interfaceSignature : "unsatisfied"
        runtime.networkPathIntentEpoch &+= 1
        // First observation while the scene is active is a baseline, not a
        // change. First observation while deferred stays pending so returning
        // to active can reconcile it (there is no earlier baseline to compare).
        if runtime.lastNetworkPathSignature == nil,
           runtime.pendingNetworkPathSignature == nil,
           runtime.networkPathDrainTask == nil,
           runtime.scene.isActiveAndResumed {
            runtime.lastNetworkPathSignature = nextSignature
            return
        }
        runtime.pendingNetworkPathSignature = nextSignature
        // The drain already in flight owns this callback: it will re-read the
        // newest pending signature after its current await. Do not block the
        // monitor callback behind that gated reconnect.
        guard runtime.networkPathDrainTask == nil else { return }
        await drainPendingNetworkPathChanges()
    }

    /// Replay a path change that arrived while the scene was inactive or a
    /// foreground resume reconnect was still in flight. Called after an active
    /// transition, once the ordered resume (if any) has exposed observation.
    func reconcileDeferredNetworkPathChange() async {
        guard runtime.pendingNetworkPathSignature != nil || runtime.networkPathDrainTask != nil else { return }
        await drainPendingNetworkPathChanges()
    }

    /// Keep at most one drain alive. A callback arriving while the worker is
    /// awaiting a reconnect updates pending intent; the worker re-reads it
    /// after the await. The outer loop also picks up a callback that landed as
    /// the previous worker was finishing, so no newest intent is left behind.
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
            // Retain the runtime while the worker awaits; the drain task is
            // transient and must not outlive the activation it reconciles.
            let task = Task { [runtime] in
                await runtime.networkPath.processPendingNetworkPathChanges()
            }
            runtime.networkPathDrainTask = task
            await task.value
            if runtime.networkPathDrainTask == task {
                runtime.networkPathDrainTask = nil
            }
        }
    }

    /// Process the newest pending intent serially. The signature is committed
    /// only after the awaited reconnect settles and only if no newer callback
    /// arrived while it was in flight; a stale completion never overwrites a
    /// newer path. Offline/revoked/unpaired changes are recorded as seen
    /// without a reconnect.
    func processPendingNetworkPathChanges() async {
        while runtime.scene.isActiveAndResumed, let desired = runtime.pendingNetworkPathSignature {
            runtime.pendingNetworkPathSignature = nil
            let epoch = runtime.networkPathIntentEpoch
            let previous = runtime.lastNetworkPathSignature
            if desired == previous {
                runtime.lastNetworkPathSignature = desired
                continue
            }
            guard desired != "unsatisfied",
                  !runtime.isRevoked,
                  runtime.isPaired,
                  let bridge = runtime.bridge else {
                runtime.lastNetworkPathSignature = desired
                continue
            }
            // A satisfied path is a real transition (the first observation is
            // recorded as the baseline above and never reaches here). Tell Core
            // so a reconnect sleeping on its backoff starts now; the dispatch is
            // idempotent and performs no network I/O. Core also reattaches the
            // paused open conversation, so the shell does not reconnect it.
            bridge.dispatchIgnoringFailure(.networkRestored)
            let hostIds = bridge.hosts.map(\.hostId)
            if !hostIds.isEmpty {
                bridge.startHostMonitor(hostIds: hostIds)
            }
            if runtime.conversation != nil {
                #if DEBUG
                if let probe = runtime.networkPathReconnectProbe {
                    await probe()
                }
                #endif
            }
            // Re-read the newest intent after the await. A completion that is
            // no longer the newest must not overwrite the newer signature.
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
    func startNetworkPathMonitor() {
        networkPath.startNetworkPathMonitor()
    }

    func handleNetworkPathChange(isSatisfied: Bool, interfaceSignature: String) async {
        await networkPath.handleNetworkPathChange(isSatisfied: isSatisfied, interfaceSignature: interfaceSignature)
    }

    func reconcileDeferredNetworkPathChange() async {
        await networkPath.reconcileDeferredNetworkPathChange()
    }
}
