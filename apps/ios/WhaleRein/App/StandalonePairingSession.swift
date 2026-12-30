// One Standalone pairing container session and where it is mounted.
//
// The temporary-bridge lifecycle lives with the runtime extension in
// `AppRuntime+Standalone.swift`; this file owns only the session value so the
// runtime group stays inside its file budget.

import Foundation
import WhaleReinMobile

/// One open pairing container. `isTemporary` is true when the app is on Cloud and
/// the bridge exists only for this flow; it is false when the active instance is
/// already Standalone and the flow reuses the active bridge.
@MainActor
final class StandalonePairingFlowSession {
    let instanceId: String
    let isTemporary: Bool
    /// Where the container is mounted; kept here so an activation replacement
    /// (CA reload) can restore the same root/sheet mode.
    var mode: StandalonePairingPresentation
    /// Lifecycle fence captured when the session opened. A CA-triggered activation
    /// reload bumps the runtime fence, so the reload refreshes this value.
    var epoch: UInt64
    let model: StandalonePairingFlowModel
    private(set) var bridge: AppStateBridge?

    init(
        instanceId: String,
        isTemporary: Bool,
        mode: StandalonePairingPresentation,
        epoch: UInt64,
        bridge: AppStateBridge,
        model: StandalonePairingFlowModel
    ) {
        self.instanceId = instanceId
        self.isTemporary = isTemporary
        self.mode = mode
        self.epoch = epoch
        self.bridge = bridge
        self.model = model
    }

    func replaceBridge(_ bridge: AppStateBridge, hasCA: Bool) {
        self.bridge = bridge
        model.replaceBridge(bridge, hasCA: hasCA)
    }

    /// Cancel a pairing attempt that is still waiting on the owner, then release
    /// the temporary controller. Dropping the reference releases Core's handle.
    func teardown() async {
        await model.cancelConfirmation()
        guard isTemporary, let bridge else { return }
        self.bridge = nil
        model.releaseBridge()
        bridge.closeConversation()
        await bridge.stopHostMonitorAndWait()
    }
}

/// Where the pairing container is mounted. The unpaired Standalone root renders
/// it inline; the Cloud welcome, a paired Standalone and Cloud deep links present
/// it as a sheet. The two modes are mutually exclusive.
enum StandalonePairingPresentation: Equatable, Sendable {
    case root
    case sheet
}

