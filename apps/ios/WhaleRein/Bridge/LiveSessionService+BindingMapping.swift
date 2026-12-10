import WhaleReinMobile

// Keep wire labels and fallback values at the UniFFI boundary so features can
// use domain types without understanding Core's serialized values.

extension FfiError {
    /// Stable classification inside the carried projection error.
    var code: ErrorCode {
        switch self {
        case let .App(error): return error.code
        }
    }
}

extension Error {
    /// Classified code for a domain or binding failure.
    ///
    /// Shells throw `SessionServiceError`; Rust throws `FfiError`; anything else
    /// is an internal failure. One accessor keeps every catch site consistent.
    var appErrorCode: AppErrorCode {
        if let service = self as? SessionServiceError { return service.code }
        if let binding = self as? FfiError {
            return LiveSessionService.appErrorCode(binding.code)
        }
        return .internalError
    }
}

extension LiveSessionService {
    /// Maps a stable Core/fixture error code. Upgrade conditions have their own
    /// non-retryable cases so the app can present an upgrade prompt instead of a
    /// generic retryable failure.
    static func map(code: String) -> AppErrorCode {
        switch code {
        case "invalid_input": return .invalidInput
        case "not_paired": return .notPaired
        case "not_found": return .unavailable
        case "revoked": return .revoked
        case "host_offline": return .hostOffline
        case "quota_exhausted": return .quotaExhausted
        case "conflict": return .conflict
        case "timeout": return .timeout
        case "cancelled": return .cancelled
        case "stale_history": return .staleHistory
        case "security", "security_error", "payload_digest_mismatch": return .security
        case "unavailable": return .unavailable
        case "protocol_version_incompatible": return .protocolVersionIncompatible
        case "unsupported_capability": return .unsupportedCapability
        default: return .internalError
        }
    }
}