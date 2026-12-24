package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.support.ForgetMode
import com.whalerein.android.state.support.ForgetReport
import com.whalerein.android.state.support.RetentionCertainty
import com.whalerein.android.state.support.RevocationReport
import com.whalerein.android.state.support.RevocationScope
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.CloudHostAccess

/** Result of one scoped Core revocation. */
internal data class RevocationResult(
    val retention: RetentionCertainty = RetentionCertainty.Certain,
    val code: String? = null,
)

/**
 * Narrow seam over Core's scoped device operations.
 *
 * Implementations must revoke exactly the requested target. Returning a typed
 * failure is always preferable to revoking a different device or Host.
 */
internal interface ScopedRevocationBackend {
    suspend fun revokeCurrentDevice(): Outcome<RevocationResult>

    suspend fun revokeCloudHostGrant(hostId: HostId): Outcome<RevocationResult>

    suspend fun revokeStandaloneDevice(deviceId: String): Outcome<RevocationResult>

    suspend fun forget(mode: ForgetMode): Outcome<Unit>
}

/** Production backend over the generated Core handle. */
internal class CoreScopedRevocationBackend(
    private val owner: AndroidCore,
) : ScopedRevocationBackend {
    override suspend fun revokeCurrentDevice(): Outcome<RevocationResult> = suspendOutcome {
        owner.appController().dispatch(AppAction.RevokeDevice)
        RevocationResult()
    }

    override suspend fun revokeCloudHostGrant(hostId: HostId): Outcome<RevocationResult> =
        suspendOutcome {
            val controller = owner.appController()
            controller.dispatch(AppAction.RevokeCloudHost(hostId.value))
            val state = controller.shellSnapshot()?.lastRevocationState
            RevocationResult(
                retention = if (state == "revoked") {
                    RetentionCertainty.Certain
                } else {
                    RetentionCertainty.Uncertain
                },
                code = state,
            )
        }

    override suspend fun revokeStandaloneDevice(
        deviceId: String,
    ): Outcome<RevocationResult> = Outcome.Failure(
        CoreFailure(
            code = "revocation_scope_unavailable",
            message = "That Standalone device cannot be revoked from this client.",
        ),
    )

    override suspend fun forget(mode: ForgetMode): Outcome<Unit> = suspendOutcome {
        val action = when (mode) {
            ForgetMode.Ordinary -> AppAction.ForgetDevice
            ForgetMode.LocalOnly -> AppAction.ForgetLocalDevice
        }
        owner.appController().dispatch(action)
    }
}

/**
 * Maps one confirmed scope to exactly one backend operation and report.
 *
 * Kept free of Android and generated Core types so the mapping is exercised by
 * JVM tests with a recording backend.
 */
internal class ScopedAccountRevoker(private val backend: ScopedRevocationBackend) {
    suspend fun revoke(scope: RevocationScope): Outcome<RevocationReport> =
        when (scope) {
            RevocationScope.CurrentDevice -> map(
                scope,
                backend.revokeCurrentDevice(),
            )
            is RevocationScope.CloudHostGrant -> map(
                scope,
                backend.revokeCloudHostGrant(scope.hostId),
            )
            is RevocationScope.StandaloneDevice -> map(
                scope,
                backend.revokeStandaloneDevice(scope.deviceId),
            )
            is RevocationScope.AppSession,
            RevocationScope.AllAppSessions,
            -> Outcome.Failure(
                CoreFailure(
                    code = "revocation_scope_mismatch",
                    message = "App sessions use the Cloud session operation.",
                ),
            )
        }

    suspend fun forget(mode: ForgetMode): Outcome<ForgetReport> =
        when (val outcome = backend.forget(mode)) {
            is Outcome.Success -> Outcome.Success(
                ForgetReport(
                    mode = mode,
                    forgotten = true,
                    remoteAuthorityRetained = mode == ForgetMode.LocalOnly,
                ),
            )
            is Outcome.Failure -> outcome
            is Outcome.Unconfirmed -> outcome
            is Outcome.Cancelled -> outcome
        }

    private fun map(
        scope: RevocationScope,
        outcome: Outcome<RevocationResult>,
    ): Outcome<RevocationReport> = when (outcome) {
        is Outcome.Success -> Outcome.Success(
            RevocationReport(
                scope = scope,
                retention = outcome.value.retention,
                retentionCode = outcome.value.code,
            ),
        )
        is Outcome.Failure -> outcome
        is Outcome.Unconfirmed -> outcome
        is Outcome.Cancelled -> outcome
    }
}

/** One Core Host row reduced to the fields that decide a revocable grant. */
internal data class HostGrantCandidate(
    val hostId: String,
    val access: CloudHostAccess,
)

/**
 * Selects only the targets Core can actually revoke.
 *
 * Cloud Host grants are revocable one Host at a time. Standalone has no
 * per-device Core operation, so it never advertises a device row that could only
 * fail; the current-device action remains available separately.
 */
internal object RevocableTargetPolicy {
    const val CLOUD_SERVICE: String = "whalerein_cloud"

    fun targets(
        service: String?,
        hosts: List<HostGrantCandidate>,
    ): com.whalerein.android.state.support.AccountRevocableTargets =
        if (service == CLOUD_SERVICE) {
            com.whalerein.android.state.support.AccountRevocableTargets(
                cloudHostGrants = hosts
                    .filter { it.access is CloudHostAccess.Authorized }
                    .map { HostId(it.hostId) },
            )
        } else {
            com.whalerein.android.state.support.AccountRevocableTargets()
        }
}
