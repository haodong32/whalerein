// Cloud account domain boundary.
//
// Presentation code only depends on this protocol. AppStateBridge forwards
// every call to Rust Core. No raw credential, revocation token, PKCE verifier
// or Cloud state is represented here: Core keeps all of them inside its
// SecretStore.

import Foundation

/// The verified Cloud account and workspace bound to the active instance.
struct CloudAccount: Equatable, Sendable, Identifiable {
    let accountId: String
    let email: String
    let issuer: String
    let subject: String
    let workspaceId: String

    var id: String { accountId }
}

/// One pending authorization-code attempt. Only the URL the system sheet opens
/// and the opaque attempt identity cross the service boundary.
struct CloudAuthAttempt: Equatable, Sendable {
    let url: URL
    let attemptId: String
}

/// Local account state used for launch restore and Settings.
struct CloudAccountStatus: Equatable, Sendable {
    let account: CloudAccount?
    let logoutPending: Bool
}

/// One computer in the signed-in account's Cloud directory.
struct CloudDirectoryHost: Identifiable, Equatable, Sendable {
    let hostId: String
    let displayName: String
    let enrolled: Bool
    let online: Bool
    let presence: String
    let observation: String
    let enrollmentState: String
    let pairingEligible: Bool
    let deviceAccess: String
    /// Classified by Core once; the presentation never re-derives the rule from
    /// `enrollmentState`/`deviceAccess`.
    let access: CloudHostAccess
    var agentCount: UInt32? = nil
    var connectedClients: UInt32? = nil
    var summaryObservedAtUnixMs: Int64? = nil
    var summaryStale: Bool? = nil

    var id: String { hostId }

    /// Match the Cloud console's Host ID label.
    var shortHostId: String {
        let tailStart = hostId.lastIndex(of: "-").map { hostId.index(after: $0) } ?? hostId.startIndex
        let tail = hostId[tailStart...]
        return String(tail.count >= 6 ? tail : hostId.suffix(8))
    }
}

enum CloudHostAccess: Equatable, Sendable {
    case authorized(online: Bool)
    case eligible(online: Bool)
    case unavailable
}

/// Result of a successfully confirmed Cloud computer connection. Core persists
/// recovery state first; the access URL and device token stay inside Core.
struct CloudConnectResult: Equatable, Sendable {
    let operationId: String?
    let hostId: String
    let deviceId: String
    let fingerprint: String
}

/// One registered client device in the signed-in Cloud workspace.
struct CloudClientDevice: Identifiable, Equatable, Sendable {
    let clientId: String
    let deviceName: String
    let platform: String
    let state: CloudDeviceState
    let createdAt: String
    let lastSeenAt: String
    let isCurrent: Bool

    var id: String { clientId }

    var isActive: Bool {
        switch state {
        case .active: true
        case .pending, .revoked, .unknown: false
        }
    }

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

/// View-facing mirror of Core's `CloudClientDeviceState`. Central reports the
/// state as free-form text, so anything outside the known vocabulary stays
/// `unknown` and never counts as active.
enum CloudDeviceState: Equatable, Sendable {
    case active
    case pending
    case revoked
    case unknown
}

/// Snapshot of registered client devices and quota usage for the workspace.
struct CloudDeviceDirectory: Equatable, Sendable {
    let devices: [CloudClientDevice]
    let limit: UInt32
    let activeCount: UInt32
}

/// Cloud account operations, implemented by `AppStateBridge` over Rust Core.
@MainActor
protocol CloudAccountService: AnyObject {
    func cloudAuthStart() async throws -> CloudAuthAttempt
    func cloudAuthComplete(callbackURL: URL) async throws -> CloudAccount
    func cloudAuthCancel() async

    func cloudStatus() async throws -> CloudAccountStatus
    func cloudRefreshStatus() async throws -> CloudAccount
    func cloudSignOut() async throws -> Bool

    func cloudHosts() async throws -> [CloudDirectoryHost]
    func connectCloud(hostId: String) async throws -> CloudConnectResult

    func cloudDevices() async throws -> CloudDeviceDirectory
    func revokeCloudDevice(clientId: String) async throws
    func removeCloudHost(hostId: String) async throws
}
