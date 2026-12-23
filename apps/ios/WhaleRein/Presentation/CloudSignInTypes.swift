// Value types for Cloud sign-in and host directory presentation state.

import Foundation

/// The activation a Cloud model belongs to. A callback that arrives after an
/// instance switch no longer matches and is discarded.
struct CloudSignInFence: Equatable, Sendable {
    let instanceId: String
    let activationGeneration: UInt64
}

enum CloudSignInPhase: Equatable, Sendable {
    case signedOut
    case restoring
    case starting
    case authorizing
    case completing
    case signedIn(CloudAccount)

    var account: CloudAccount? {
        if case .signedIn(let account) = self { return account }
        return nil
    }

    var isSignedIn: Bool { account != nil }
}

/// Directory presentation states. `unavailable` is a failed read, never an
/// empty account.
enum CloudDirectoryState: Equatable, Sendable {
    case idle
    case loading
    case empty
    case loaded([CloudDirectoryHost])
    case unavailable(AppErrorCode)

    var hosts: [CloudDirectoryHost] {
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
    case unavailable(AppErrorCode)
}

/// Automatic landing decision after Cloud directory loads.
enum CloudLandingRoute: Equatable, Sendable {
    case openAuthorized(CloudDirectoryHost)
    case autoConnect(CloudDirectoryHost)
    case showPicker
}
