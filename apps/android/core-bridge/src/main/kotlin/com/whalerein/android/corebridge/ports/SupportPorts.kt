package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.corebridge.BridgeFailure
import com.whalerein.android.state.core.CoreFailure
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.support.AccountConnection
import com.whalerein.android.state.support.AccountPort
import com.whalerein.android.state.support.AccountRevocableTargets
import com.whalerein.android.state.support.AccountStatus
import com.whalerein.android.state.support.AppSessionInfo
import com.whalerein.android.state.support.CloudAccountState
import com.whalerein.android.state.support.CoreFailureSummary
import com.whalerein.android.state.support.CoreFailureSummaryPort
import com.whalerein.android.state.support.ForgetMode
import com.whalerein.android.state.support.ForgetReport
import com.whalerein.android.state.support.OperationAuthorization
import com.whalerein.android.state.support.OperationAuthorizationState
import com.whalerein.android.state.support.OperationInventory
import com.whalerein.android.state.support.OperationRecoveryRequest
import com.whalerein.android.state.support.OperationScope
import com.whalerein.android.state.support.OperationStatus
import com.whalerein.android.state.support.OperationsPort
import com.whalerein.android.state.support.RecoveredOperation
import com.whalerein.android.state.support.RetainedOperation
import com.whalerein.android.state.support.RetainedOperationKind
import com.whalerein.android.state.support.RetentionCertainty
import com.whalerein.android.state.support.RevocationReport
import com.whalerein.android.state.support.RevocationScope
import com.whalerein.android.state.support.SignOutReport
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppRetainedOperation

private fun AppRetainedOperation.kind(): RetainedOperationKind = when (operationKind) {
    com.whalerein.android.corebridge.RetainedOperationKind.SEND -> RetainedOperationKind.Send
    com.whalerein.android.corebridge.RetainedOperationKind.PAIRING ->
        RetainedOperationKind.CloudPairing
    else -> RetainedOperationKind.Control
}

private fun AppRetainedOperation.status(): OperationStatus = when (status) {
    "confirmed" -> OperationStatus.Confirmed
    "failed" -> OperationStatus.Failed
    "uncertain" -> OperationStatus.Unconfirmed
    else -> OperationStatus.Pending
}

private fun AppRetainedOperation.toModel(instance: InstanceId): RetainedOperation =
    RetainedOperation(
        operationId = operationId,
        kind = kind(),
        status = status(),
        scope = OperationScope(
            instanceId = instance,
            hostId = hostId?.let(::HostId),
            sessionId = sessionId?.let(::SessionId),
        ),
        createdAtEpochMillis = 0,
        updatedAtEpochMillis = 0,
        label = kind,
        attemptId = null,
    )

internal class OperationsAdapter(private val owner: AndroidCore) : OperationsPort {
    override suspend fun inventory(instance: InstanceId): Outcome<OperationInventory> = suspendOutcome {
        val bridge = owner.appController()
        bridge.dispatch(AppAction.LoadRetainedOperations)
        val shell = bridge.shellSnapshot()
            ?: throw BridgeFailure.Unavailable("operation inventory is unavailable")
        OperationInventory(
            operations = (shell.retainedOperations + shell.pendingOperations)
                .map { it.toModel(instance) },
        )
    }

    override suspend fun authorization(scope: OperationScope): Outcome<OperationAuthorization> =
        Outcome.Success(
            OperationAuthorization(
                state = if (scope.instanceId == owner.activeInstance) {
                    OperationAuthorizationState.Authorized
                } else {
                    OperationAuthorizationState.ForeignAccount
                },
            ),
        )

    override suspend fun recover(
        request: OperationRecoveryRequest,
    ): Outcome<RecoveredOperation> = suspendOutcome {
        val operation = request.operation
        val bridge = owner.appController()
        val status = if (operation.kind == RetainedOperationKind.Send) {
            bridge.dispatch(
                AppAction.RecoverRetainedSend(
                    operationId = operation.operationId,
                    follow = true,
                ),
            )
            bridge.shellSnapshot()
                ?.retainedOperations
                ?.firstOrNull { it.operationId == operation.operationId }
                ?.status
                ?: throw BridgeFailure.NotFound("send operation is not retained")
        } else {
            bridge.dispatch(AppAction.RecoverPendingCommand(operation.operationId))
            bridge.shellSnapshot()
                ?.let { it.retainedOperations + it.pendingOperations }
                ?.firstOrNull { it.operationId == operation.operationId }
                ?.status
                ?: throw BridgeFailure.NotFound("operation is not retained")
        }
        when (status) {
            "confirmed" -> RecoveredOperation.Confirmed(operation.operationId)
            "failed" -> throw BridgeFailure.Unavailable("operation failed")
            else -> RecoveredOperation.Unconfirmed(
                operation.operationId,
                CoreFailure("uncertain", "The operation is still unconfirmed.", retryable = true),
            )
        }
    }
}

internal class AccountAdapter(
    private val owner: AndroidCore,
    private val revocationBackend: ScopedRevocationBackend = CoreScopedRevocationBackend(owner),
) : AccountPort {
    private val revoker = ScopedAccountRevoker(revocationBackend)
    override suspend fun status(instance: InstanceId): Outcome<AccountStatus> = outcomeOf {
        val cloud = owner.appController().cloudSnapshot()
        val account = cloud?.account
        AccountStatus(
            state = when {
                account != null -> CloudAccountState.SignedIn
                cloud?.logoutPending == true -> CloudAccountState.PendingRemoteSignOut
                else -> CloudAccountState.SignedOut
            },
            accountId = account?.accountId,
            workspace = account?.workspaceId,
            connection = AccountConnection.Online,
        )
    }

    override suspend fun signOut(
        instance: InstanceId,
        connection: AccountConnection,
    ): Outcome<SignOutReport> = outcomeOf {
        owner.appController().dispatch(AppAction.CloudSignOut)
        SignOutReport(
            localSignedOut = true,
            remotePending = owner.appController().cloudSnapshot()?.logoutPending == true,
            connection = connection,
        )
    }

    override suspend fun listAppSessions(instance: InstanceId): Outcome<List<AppSessionInfo>> =
        outcomeOf {
            owner.appController().dispatch(AppAction.CloudAccountSessions)
            val cloud = owner.appController().cloudSnapshot()
            val current = cloud?.currentSessionId
            cloud?.sessions.orEmpty().map { session ->
                AppSessionInfo(
                    sessionId = session.sessionId,
                    deviceLabel = session.instanceId,
                    createdAtEpochMillis = session.expiresAt.toLong(),
                    current = session.sessionId == current,
                )
            }
        }

    override suspend fun revokeAppSession(
        instance: InstanceId,
        sessionId: String?,
    ): Outcome<RevocationReport> = outcomeOf {
        val controller = owner.appController()
        controller.dispatch(
            if (sessionId == null) AppAction.CloudRevokeAllSessions
            else AppAction.CloudRevokeSession(sessionId),
        )
        val cloud = controller.cloudSnapshot()
        val state = if (sessionId == null) {
            if (cloud?.logoutPending == true) "pending" else "revoked"
        } else {
            cloud?.sessions?.firstOrNull { it.sessionId == sessionId }?.state ?: "pending"
        }
        RevocationReport(
            scope = if (sessionId == null) RevocationScope.AllAppSessions
            else RevocationScope.AppSession(sessionId),
            retention = if (state == "revoked") RetentionCertainty.Certain
            else RetentionCertainty.Uncertain,
            retentionCode = state,
        )
    }

    override suspend fun revocableTargets(
        instance: InstanceId,
    ): Outcome<AccountRevocableTargets> = suspendOutcome {
        val profile = owner.appConfig().instances.firstOrNull { it.id == instance.value }
        val hosts = if (profile?.service == RevocableTargetPolicy.CLOUD_SERVICE) {
            owner.appController().dispatch(AppAction.CloudDirectory)
            owner.appController().cloudSnapshot()?.directory.orEmpty()
                .map { HostGrantCandidate(it.hostId, it.access) }
        } else {
            emptyList()
        }
        RevocableTargetPolicy.targets(profile?.service, hosts)
    }

    override suspend fun revokeCurrentDevice(instance: InstanceId): Outcome<RevocationReport> =
        report(RevocationScope.CurrentDevice, revoker.revoke(RevocationScope.CurrentDevice))

    override suspend fun revokeCloudHostGrant(
        instance: InstanceId,
        hostId: HostId,
    ): Outcome<RevocationReport> {
        val scope = RevocationScope.CloudHostGrant(hostId)
        return report(scope, revoker.revoke(scope))
    }

    override suspend fun revokeStandaloneDevice(
        instance: InstanceId,
        deviceId: String,
    ): Outcome<RevocationReport> {
        val scope = RevocationScope.StandaloneDevice(deviceId)
        return report(scope, revoker.revoke(scope))
    }

    override suspend fun forget(
        instance: InstanceId,
        mode: ForgetMode,
    ): Outcome<ForgetReport> = revoker.forget(mode)

    private fun report(
        scope: RevocationScope,
        outcome: Outcome<RevocationReport>,
    ): Outcome<RevocationReport> = when (outcome) {
        is Outcome.Success -> Outcome.Success(outcome.value.copy(scope = scope))
        else -> outcome
    }
}

internal class CoreFailureSummaryAdapter(private val owner: AndroidCore) : CoreFailureSummaryPort {
    override suspend fun lastFailure(instance: InstanceId): Outcome<CoreFailureSummary?> = outcomeOf {
        if (instance != owner.activeInstance) return@outcomeOf null
        val bridge = owner.appController()
        runCatching { bridge.dispatch(AppAction.LoadDiagnostics) }
        val diagnostics = bridge.diagnosticsSnapshot() ?: return@outcomeOf null
        val code = diagnostics.lastFailureCode ?: return@outcomeOf null
        CoreFailureSummary(
            code = code,
            occurredAtEpochMillis = diagnostics.capturedAtUnixMs ?: 0L,
            level = "ERROR",
        )
    }

    override suspend fun clear(instance: InstanceId): Outcome<Unit> = suspendOutcome {
        owner.appController().dispatch(AppAction.ClearDiagnostics)
    }
}
