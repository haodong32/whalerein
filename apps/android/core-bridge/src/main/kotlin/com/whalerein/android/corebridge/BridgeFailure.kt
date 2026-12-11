package com.whalerein.android.corebridge

/**
 * Failure raised by the bridge adapters when a projected read or command cannot
 * complete.
 *
 * Rust throws `com.whalerein.android.corebridge.FfiException`; this type is the
 * Kotlin-side carrier so an adapter never needs to construct a generated class.
 * `code` is the stable, redacted wire token `:state` renders; `message` is a
 * fixed explanation that never contains Host text, secrets or paths.
 */
sealed class BridgeFailure(
    val code: String,
    val retryable: Boolean,
    message: String,
) : Exception(message) {
    class InvalidInput(message: String) : BridgeFailure("invalid_input", false, message)

    class NotPaired(message: String) : BridgeFailure("not_paired", false, message)

    class NotFound(message: String) : BridgeFailure("not_found", false, message)

    class Revoked(message: String) : BridgeFailure("revoked", false, message)

    class HostOffline(message: String) : BridgeFailure("host_offline", true, message)

    class QuotaExhausted(message: String) : BridgeFailure("quota_exhausted", false, message)

    class Unavailable(message: String) : BridgeFailure("unavailable", true, message)

    class Conflict(message: String) : BridgeFailure("conflict", false, message)

    class Timeout(message: String) : BridgeFailure("timeout", true, message)

    class Cancelled(message: String) : BridgeFailure("cancelled", true, message)

    class StaleHistory(message: String) : BridgeFailure("stale_history", false, message)

    class Security(message: String) : BridgeFailure("security", false, message)

    class ProtocolVersionIncompatible(message: String) :
        BridgeFailure("protocol_incompatible", false, message)

    class UnsupportedCapability(message: String) :
        BridgeFailure("capability_missing", false, message)

    class Internal(message: String) : BridgeFailure("internal", true, message)
}