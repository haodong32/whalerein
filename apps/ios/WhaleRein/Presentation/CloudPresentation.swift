// Presentation-only decoration over Core's generated Cloud records.
//
// The shell renders Core's UniFFI records directly; these helpers only format
// them for display (short identifiers and localized platform names). They never
// re-derive a permission, connectivity or lifecycle decision.

import Foundation
import WhaleReinMobile

extension CloudDirectoryHostEntry: @retroactive Identifiable {
    public var id: String { hostId }

    /// Match the Cloud console's Host ID label.
    var shortHostId: String {
        let tailStart = hostId.lastIndex(of: "-").map { hostId.index(after: $0) }
            ?? hostId.startIndex
        let tail = hostId[tailStart...]
        return String(tail.count >= 6 ? tail : hostId.suffix(8))
    }
}

extension CloudClientDeviceInfo: @retroactive Identifiable {
    public var id: String { clientId }

    /// Whether Core's typed device state counts this device as active.
    var isActive: Bool { stateKind == .active }

    var displayLabel: String {
        if !deviceName.isEmpty {
            return deviceName
        }
        switch platform {
        case "ios": return "iOS"
        case "android": return "Android"
        case "cli": return "CLI"
        default: return String(clientId.suffix(8))
        }
    }
}

extension CloudAccountProfile: @retroactive Identifiable {
    public var id: String { accountId }
}

extension CloudSnapshot {
    /// The signed-out, empty projection a shell renders before Core publishes.
    static let empty = CloudSnapshot(
        loading: false,
        platform: "",
        environment: "",
        phase: .signedOut,
        authAttempt: nil,
        account: nil,
        logoutPending: false,
        currentSessionId: nil,
        sessions: [],
        directory: [],
        directoryFresh: false,
        landing: .showPicker,
        devices: [],
        deviceLimit: 0,
        activeDeviceCount: 0,
        connectingHostId: nil,
        lastConnect: nil,
        removalRetry: nil,
        lastRevocationState: nil,
        error: nil,
        errorScope: nil
    )
}
