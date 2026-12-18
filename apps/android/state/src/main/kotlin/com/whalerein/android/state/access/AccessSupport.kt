package com.whalerein.android.state.access

import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.DiagnosticEvent
import com.whalerein.android.state.core.DiagnosticLevel
import com.whalerein.android.state.core.DiagnosticSink
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.InstanceKind
import com.whalerein.android.state.core.Outcome
import kotlinx.coroutines.CancellationException

/** Stages owned by the access slice. */
internal object AccessStage {
    const val Startup = "startup"
    const val Login = "login"
    const val Profile = "profile"
    const val Transport = "transport"
}

/** No local Standalone profile exists, so there is no instance to pair on. */
internal const val StandaloneProfileUnavailable = "standalone_profile_unavailable"

/** The Standalone profile exists but activating it failed; the previous profile stays. */
internal const val StandaloneProfileActivationFailed = "standalone_profile_activation_failed"

/**
 * Makes the local Standalone profile active before a Standalone entry opens.
 *
 * Pairing is a Standalone-only Core action, so dispatching it while the Cloud
 * profile is active is rejected. Callers run this pre-step and navigate only
 * when it returns null; a non-null failure leaves the previous profile active.
 *
 * @param knownProfiles the caller's already-listed profiles, used to avoid a
 *   second directory read; a fresh [ProfilePort.list] is only read when empty.
 */
internal suspend fun ensureStandaloneProfileActive(
    profiles: ProfilePort,
    diagnostics: DiagnosticSink,
    knownProfiles: List<Profile> = emptyList(),
): CoreFailure? {
    val active = profiles.active().valueOrNull() ?: knownProfiles.firstOrNull { it.active }
    if (active?.kind == InstanceKind.Standalone) return null
    val available = knownProfiles.ifEmpty { profiles.list().valueOrNull().orEmpty() }
    val target = available.firstOrNull { it.kind == InstanceKind.Standalone }
        ?: return CoreFailure(
            StandaloneProfileUnavailable,
            "No Standalone profile is available on this device.",
        )
    if (target.active) return null
    val result = guardedPortCall(
        diagnostics,
        AccessStage.Profile,
        "profile_activate_standalone",
        target.instance,
    ) {
        profiles.activate(target.instance)
    }
    if (result !is Outcome.Success) {
        return CoreFailure(
            StandaloneProfileActivationFailed,
            "The Standalone profile could not be activated.",
            retryable = result.asFailure().retryable,
        )
    }
    val activated = result.value.active
    return if (activated.instance == target.instance && activated.kind == InstanceKind.Standalone) {
        null
    } else {
        CoreFailure(
            StandaloneProfileActivationFailed,
            "The Standalone profile could not be activated.",
        )
    }
}

/**
 * Emits one redacted event.
 *
 * Callers pass only fixed codes and small correlation identities; no callback
 * URL, code, verifier, token, fingerprint or path ever becomes a field.
 */
internal fun DiagnosticSink.accessEvent(
    level: DiagnosticLevel,
    event: String,
    stage: String,
    code: String? = null,
    instanceId: InstanceId? = null,
) {
    emit(
        DiagnosticEvent(
            level = level,
            event = event,
            stage = stage,
            code = code,
            instanceId = instanceId?.value,
        ),
    )
}

/**
 * Runs one port interaction, converting an unexpected throwable into a typed
 * failure with a redacted diagnostic. Cancellation is never swallowed.
 */
internal suspend fun <T> guardedPortCall(
    diagnostics: DiagnosticSink,
    stage: String,
    event: String,
    instanceId: InstanceId? = null,
    block: suspend () -> Outcome<T>,
): Outcome<T> = try {
    block()
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    diagnostics.accessEvent(
        level = DiagnosticLevel.Error,
        event = "${event}_exception",
        stage = stage,
        code = "unexpected_failure",
        instanceId = instanceId,
    )
    Outcome.Failure(CoreFailure("unexpected_failure", "The operation could not be completed.", true))
}

/** Maps a non-success outcome to a typed failure for presentation. */
internal fun <T> Outcome<T>.asFailure(): CoreFailure = when (this) {
    is Outcome.Failure -> failure
    is Outcome.Unconfirmed -> failure
    Outcome.Cancelled -> CoreFailure("cancelled", "The operation was cancelled.", retryable = true)
    is Outcome.Success -> CoreFailure("unexpected_success", "The operation completed.")
}
