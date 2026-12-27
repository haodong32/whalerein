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

/// App-level OAuth callback routing for Cloud sign-in.
///
/// Core still owns exchange-time state validation and rejects a callback that
/// does not match the pending attempt. The shell uses this only to route a
/// callback delivered through the app URL handler to the attempt currently
/// waiting on the system sheet, so a stale or foreign callback cannot cancel it.
enum CloudAuthCallbackState {
    static func matches(_ callback: URL, expectedState: String?) -> Bool {
        guard let expectedState else { return true }
        guard let callbackState = formValue(named: "state", in: callback) else {
            return false
        }
        return callbackState == expectedState
    }

    /// Decode one `application/x-www-form-urlencoded` query value the same way
    /// Core's OAuth callback parser does (`+` is a space, percent escapes are
    /// UTF-8). `URLComponents` leaves `+` literal and cannot distinguish `+`
    /// from `%2B`, so compare form-decoded raw pairs instead.
    static func formValue(named name: String, in url: URL) -> String? {
        guard let query = url.query else { return nil }
        for pair in query.split(separator: "&", omittingEmptySubsequences: true) {
            let parts = pair.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            guard let rawName = parts.first.map(String.init),
                  formDecode(rawName) == name
            else { continue }
            return parts.count > 1 ? formDecode(String(parts[1])) : ""
        }
        return nil
    }

    private static func formDecode(_ value: String) -> String {
        let plus = value.replacingOccurrences(of: "+", with: " ")
        return plus.removingPercentEncoding ?? plus
    }
}
