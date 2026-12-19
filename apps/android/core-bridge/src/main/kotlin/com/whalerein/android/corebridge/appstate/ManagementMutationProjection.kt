// Shared projection rules for create/fork management snapshots.

package com.whalerein.android.corebridge.appstate

import com.whalerein.android.corebridge.AppError
import com.whalerein.android.corebridge.MutationStatus
import com.whalerein.android.corebridge.SessionManagementSnapshot
import com.whalerein.android.corebridge.StoreSnapshot
import com.whalerein.android.corebridge.ports.toStableCoreFailure
import com.whalerein.android.state.core.CoreFailure

internal object ManagementMutationProjection {
    /** Management view carried by a snapshot, or null when it has none. */
    fun managementFor(
        snapshot: StoreSnapshot?,
        minRevision: ULong,
    ): SessionManagementSnapshot? {
        val management = when (snapshot) {
            is StoreSnapshot.All -> snapshot.v1.sessionManagement
            is StoreSnapshot.SessionManagement -> snapshot.v1
            else -> return null
        }
        return management.takeIf { it.revision > minRevision }
    }

    /** Revision read used to fence a newly started create/fork request. */
    fun currentRevision(snapshot: StoreSnapshot?): ULong = when (snapshot) {
        is StoreSnapshot.All -> snapshot.v1.sessionManagement.revision
        is StoreSnapshot.SessionManagement -> snapshot.v1.revision
        else -> 0uL
    }

    /**
     * Classifies a create/fork slot and resolves its confirmed session id from
     * the slot or a matching retained mutation. A retained mutation is only
     * consulted while the slot is idle; retained results are marked so fork can
     * keep its documented `workingDirectoryAvailable = false` fallback.
     */
    fun project(
        management: SessionManagementSnapshot,
        kind: String,
        hostId: String,
        status: MutationStatus,
        slotSessionId: String?,
        error: AppError?,
    ): ManagementMutationOutcome {
        val retainedId = management.retainedMutation
            ?.takeIf {
                it.kind == kind && it.hostId == hostId && it.sessionId.isNotEmpty()
            }
            ?.sessionId
        return when (status) {
            MutationStatus.IDLE -> retainedId
                ?.let { ManagementMutationOutcome.Confirmed(it, retained = true) }
                ?: ManagementMutationOutcome.Idle
            MutationStatus.SUBMITTING -> ManagementMutationOutcome.Submitting
            MutationStatus.CONFIRMED -> slotSessionId
                ?.let { ManagementMutationOutcome.Confirmed(it, retained = false) }
                ?: ManagementMutationOutcome.Failed(failure(error))
            MutationStatus.UNCERTAIN ->
                ManagementMutationOutcome.Unconfirmed(failure(error))
            MutationStatus.FAILED ->
                if (error?.code?.name == "UNSUPPORTED") {
                    ManagementMutationOutcome.Unsupported
                } else {
                    ManagementMutationOutcome.Failed(failure(error))
                }
        }
    }

    private fun failure(error: AppError?): CoreFailure =
        error?.toStableCoreFailure() ?: CoreFailure("internal", "", retryable = false)
}

internal sealed class ManagementMutationOutcome {
    data object Idle : ManagementMutationOutcome()
    data object Submitting : ManagementMutationOutcome()
    data object Unsupported : ManagementMutationOutcome()
    data class Confirmed(
        val sessionId: String,
        val retained: Boolean,
    ) : ManagementMutationOutcome()
    data class Unconfirmed(val failure: CoreFailure) : ManagementMutationOutcome()
    data class Failed(val failure: CoreFailure) : ManagementMutationOutcome()
}
