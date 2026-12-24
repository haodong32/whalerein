// Failures that can block activation before Core publishes a projection.
//
// These are the shell's own boundaries: the device Keychain, the client
// configuration document, and opening a `MobileAppController`. Everything Core
// reports after a controller exists uses the generated `ErrorCode` instead.

import Foundation
import WhaleReinMobile

enum BootstrapError: Error, Equatable, LocalizedError, Sendable {
    /// The device Keychain could not be read (locked or unavailable).
    case keychainUnavailable
    /// The client configuration document is invalid or could not be written.
    case configuration
    /// No bridge could be opened; the Core code says why.
    case bridgeUnavailable(ErrorCode)

    /// Core code this activation failure carries for diagnostics.
    var coreCode: ErrorCode {
        switch self {
        case .keychainUnavailable: return .unauthorized
        case .configuration: return .invalidInput
        case .bridgeUnavailable(let code): return code
        }
    }

    var errorKey: L10nKey {
        switch self {
        case .keychainUnavailable: return .errorKeychainUnavailable
        case .configuration: return .errorConfiguration
        case .bridgeUnavailable(let code): return code.errorKey
        }
    }

    var errorDescription: String? { errorKey.string }

    /// Developer-facing token for structured logs. Never shown to the user.
    var logToken: String {
        switch self {
        case .keychainUnavailable: return "keychain_unavailable"
        case .configuration: return "configuration"
        case .bridgeUnavailable(let code): return code.logToken
        }
    }
}
