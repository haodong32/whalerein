// Pure presentation decisions for switching Cloud hosts from the paired root's
// host switcher. The paired root has no directory-level error banner, so a
// failed switch, a stale directory and an in-flight connect all need explicit
// feedback; keeping the decisions here makes them unit-testable without
// rendering.

import Foundation
import WhaleReinMobile

/// Feedback and switchable hosts for one paired-root Cloud host switcher.
struct CloudHostSwitcherPresentation: Equatable {
    /// Error state the paired root renders above the session list.
    struct Feedback: Equatable {
        let errorCode: ErrorCode
        let errorKey: L10nKey
        /// Quota failures can be resolved from the devices sheet.
        let offersManageDevices: Bool
    }

    let feedback: Feedback?
    let eligibleHosts: [CloudDirectoryHostEntry]
    let connectingHostId: String?

    /// True while a Cloud connect is running. The model ignores a second
    /// connect start, so other switcher rows must not look actionable.
    var blocksOtherSwitches: Bool { connectingHostId != nil }

    @MainActor
    init(cloud: CloudSignInModel?, pairedHostIds: Set<String>) {
        guard let cloud else {
            feedback = nil
            eligibleHosts = []
            connectingHostId = nil
            return
        }
        // The paired root has no directory banner, so it must render the same
        // directory failure the directory screen would: a failed read that
        // retained no rows lives only in Core's scoped record.
        feedback = cloud.directoryFailureCode.map { code in
            Feedback(
                errorCode: code,
                errorKey: code.errorKey,
                offersManageDevices: code == .deviceQuotaExceeded
            )
        }
        connectingHostId = cloud.directory.isConnectingHostId
        // A stale directory cannot open or connect; offering its rows would
        // make the tap a silent no-op. The refresh error is surfaced instead.
        guard cloud.directory.isFresh else {
            eligibleHosts = []
            return
        }
        eligibleHosts = cloud.directory.state.hosts.filter { candidate in
            !pairedHostIds.contains(candidate.hostId)
                && CloudDirectoryRowPresentation.canConnect(candidate)
        }
    }

    /// The state label a switcher row shows for an eligible host.
    func statusKey(for host: CloudDirectoryHostEntry) -> L10nKey {
        connectingHostId == host.hostId
            ? .conversationConnectionConnecting
            : .cloudHostOnline
    }

    func isSwitchDisabled(for host: CloudDirectoryHostEntry) -> Bool {
        blocksOtherSwitches
    }
}
