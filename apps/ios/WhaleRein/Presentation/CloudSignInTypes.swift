// Value types for Cloud sign-in and host directory presentation state.

import Foundation
import WhaleReinMobile

/// The activation a Cloud model belongs to. A callback that arrives after an
/// instance switch no longer matches and is discarded.
struct CloudSignInFence: Equatable, Sendable {
    let instanceId: String
    let activationGeneration: UInt64
}

/// Transient OAuth presentation phases owned by the system-sheet glue. The
/// signed-in/signed-out phase itself is Core's (`CloudPhase`).
enum CloudSignInPhase: Equatable, Sendable {
    case signedOut
    case restoring
    case starting
    case authorizing
    case completing
    case signedIn(CloudAccountProfile)

    var account: CloudAccountProfile? {
        if case .signedIn(let account) = self { return account }
        return nil
    }

    var isSignedIn: Bool { account != nil }
}

extension CloudSignInPhase {
    /// Cancel is offered only while the system sheet is being prepared or is on
    /// screen. Once a callback is handed to Core, the exchange is in flight:
    /// cancelling cannot revoke an already-accepted session, and dropping the
    /// completion would also skip the signed-in directory load.
    var isCancellable: Bool {
        self == .starting || self == .authorizing
    }
}

enum CloudSignInRecovery {
    /// A failed exchange whose remote outcome is unknown. Core keeps the
    /// pending attempt for `CloudAuthRecover` on exactly these codes.
    static func isUncertain(_ code: ErrorCode) -> Bool {
        code == .timeout || code == .unavailable || code == .hostOffline
    }
}

/// Directory presentation states. `unavailable` is a failed read, never an
/// empty account.
enum CloudDirectoryState: Equatable, Sendable {
    case idle
    case loading
    case empty
    case loaded([CloudDirectoryHostEntry])
    case unavailable(ErrorCode)

    var hosts: [CloudDirectoryHostEntry] {
        if case .loaded(let hosts) = self { return hosts }
        return []
    }
}

/// Signed-in device sheet presentation states. `unavailable` is a failed read,
/// never an empty workspace: the quota-recovery sheet must offer an error and a
/// retry instead of claiming there are no active devices.
enum CloudDevicesPresentation: Equatable, Sendable {
    case loading
    case empty
    case list
    case unavailable(ErrorCode)
}
