package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.corebridge.BridgeFailure
import com.whalerein.android.state.access.CaImportState
import com.whalerein.android.state.access.CloudAttempt
import com.whalerein.android.state.access.CloudAuthPort
import com.whalerein.android.state.access.CloudAuthResult
import com.whalerein.android.state.access.CloudAuthStartResult
import com.whalerein.android.state.access.CloudSession
import com.whalerein.android.state.access.CredentialState
import com.whalerein.android.state.access.DirectoryHostView
import com.whalerein.android.state.access.DirectoryPort
import com.whalerein.android.state.access.ExternalAuthorization
import com.whalerein.android.state.access.ExternalEntryPort
import com.whalerein.android.state.access.ExternalTarget
import com.whalerein.android.state.access.FingerprintCheck
import com.whalerein.android.state.access.HostAvailability
import com.whalerein.android.state.access.HostConnection
import com.whalerein.android.state.access.HostSelection
import com.whalerein.android.state.access.LanPermissionState
import com.whalerein.android.state.access.PairingPort
import com.whalerein.android.state.access.PairingResult
import com.whalerein.android.state.access.Profile
import com.whalerein.android.state.access.ProfileActivation
import com.whalerein.android.state.access.ProfilePort
import com.whalerein.android.state.access.ProfileStorageScope
import com.whalerein.android.state.access.ProfileValidation
import com.whalerein.android.state.access.StandaloneInvitation
import com.whalerein.android.state.access.StandaloneTarget
import com.whalerein.android.state.access.StartupPort
import com.whalerein.android.state.access.StartupSnapshot
import com.whalerein.android.state.access.TransportValidation
import com.whalerein.android.corebridge.InstanceInput
import com.whalerein.android.corebridge.InstanceView
import com.whalerein.android.corebridge.appConfigRemoveInstance
import com.whalerein.android.corebridge.appConfigSaveInstance
import com.whalerein.android.corebridge.appConfigSetActive
import com.whalerein.android.corebridge.appConfigValidateInstance
import com.whalerein.android.corebridge.appstate.AppControllerBridge
import com.whalerein.android.corebridge.secret.AndroidSecretStore
import com.whalerein.android.corebridge.SecretStoreException
import com.whalerein.android.state.core.AttemptId
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.InstanceKind
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.state.core.SessionRef
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.CloudHostAccess
import com.whalerein.android.corebridge.CloudPhase
import com.whalerein.android.corebridge.HostConnectionState
import com.whalerein.android.corebridge.PairingSnapshot
import com.whalerein.android.corebridge.SessionRef as AppSessionRef

internal suspend fun <T> onIo(block: () -> T): T = withContext(Dispatchers.IO) { block() }

internal fun profileFor(owner: AndroidCore, instance: InstanceView): Profile = Profile(
    instance = InstanceId(instance.id),
    label = instance.id,
    kind = if (instance.service == "standalone") InstanceKind.Standalone else InstanceKind.Cloud,
    active = owner.activeInstance.value == instance.id,
    backupExcluded = true,
)

internal fun com.whalerein.android.corebridge.CloudAccountProfile.toSession(
    instance: InstanceId,
    environment: String,
): CloudSession = cloudSessionFrom(
    instance = instance,
    accountId = accountId,
    workspaceId = workspaceId,
    environment = environment,
)

internal class CloudAuthAdapter(
    private val owner: AndroidCore,
    private val store: AccessRecordStore,
    private val nowMillis: () -> Long = { System.currentTimeMillis() },
) : CloudAuthPort {
    override suspend fun pendingAttempt(instance: InstanceId): Outcome<CloudAttempt?> {
        val attempt = store.readPending(instance) ?: return Outcome.Success(null)
        // An attempt started under another profile environment belongs to that
        // environment and must not be completed from this one.
        if (attempt.environment != owner.currentCloudEnvironment()) {
            store.clearPending(instance)
            return Outcome.Success(null)
        }
        if (attempt.expiresAtEpochMillis <= nowMillis()) {
            // Report the expired attempt once so the model can explain it, but
            // do not keep presenting it on every later launch.
            store.clearPending(instance)
        }
        return Outcome.Success(attempt)
    }

    override fun androidRedirectUri(environment: String): String =
        com.whalerein.android.corebridge.androidRedirectUri(environment)

    override suspend fun start(
        instance: InstanceId,
        environment: String,
    ): Outcome<CloudAuthStartResult> {
        // The active profile owns the environment. A route that asks for a
        // different one is a wiring bug, and silently starting would bind the
        // attempt to the wrong scope.
        val active = owner.currentCloudEnvironment()
        if (environment != active) {
            return Outcome.Failure(
                com.whalerein.android.state.core.CoreFailure(
                    "environment_mismatch",
                    "The sign-in attempt did not match the active profile.",
                ),
            )
        }
        return suspendOutcome {
            owner.appController().dispatch(AppAction.CloudAuthStartAndroid(active))
            val cloud = owner.appController().cloudSnapshot()
            val attempt = cloud?.authAttempt
            if (attempt != null) {
                val view = cloudAttemptFrom(
                    attemptId = attempt.attemptId,
                    authorizationUrl = attempt.url,
                    redirectUri = androidRedirectUri(active),
                    environment = active,
                    startedAtEpochMillis = nowMillis(),
                )
                store.writePending(instance, view)
                CloudAuthStartResult.Attempt(view)
            } else {
                val account = cloud?.account?.takeIf { cloud.phase == CloudPhase.SIGNED_IN }
                    ?: throw IllegalStateException("missing cloud auth attempt")
                store.clearPending(instance)
                CloudAuthStartResult.Recovered(account.toSession(instance, active))
            }
        }
    }

    override suspend fun complete(
        instance: InstanceId,
        attemptId: AttemptId,
        callbackUri: String,
    ): CloudAuthResult = try {
        val expected = store.readPending(instance)
        when {
            expected == null -> CloudAuthResult.Rejected("attempt_missing")
            expected.attemptId != attemptId -> CloudAuthResult.Rejected("attempt_mismatch")
            expected.expiresAtEpochMillis <= nowMillis() -> {
                store.clearPending(instance)
                CloudAuthResult.Expired
            }

            else -> {
                // Consume before the exchange so a replayed App Link callback
                // can never invoke Core's exchange twice. The attempt remains
                // recoverable through `recoverLostExchange` because Core keeps
                // its own copy.
                store.clearPending(instance)
                when (val account = suspendOutcome {
                    owner.appController().dispatch(AppAction.CloudAuthComplete(callbackUri))
                    owner.appController().cloudSnapshot()?.account
                        ?: throw IllegalStateException("missing cloud account")
                }) {
                    is Outcome.Success -> CloudAuthResult.Success(
                        account.value.toSession(instance, expected.environment),
                    )

                    is Outcome.Unconfirmed -> CloudAuthResult.Unconfirmed(account.failure)
                    is Outcome.Failure -> if (account.failure.code == "expired") {
                        CloudAuthResult.Expired
                    } else {
                        CloudAuthResult.Rejected(account.failure.code)
                    }

                    Outcome.Cancelled -> CloudAuthResult.Cancelled
                }
            }
        }
    } catch (error: Throwable) {
        if (error is kotlinx.coroutines.CancellationException) throw error
        val failure = error.toCoreFailure()
        when (failure.code) {
            "timeout", "unavailable", "host_offline" -> CloudAuthResult.Unconfirmed(failure)
            "cancelled" -> CloudAuthResult.Cancelled
            else -> CloudAuthResult.Rejected(failure.code)
        }
    }

    override suspend fun recoverLostExchange(
        instance: InstanceId,
        attemptId: AttemptId,
    ): CloudAuthResult = try {
        val environment = store.readPending(instance)?.environment
            ?: owner.currentCloudEnvironment()
        val account = suspendOutcome {
            owner.appController().dispatch(AppAction.CloudAuthRecover)
            owner.appController().cloudSnapshot()?.account
                ?: throw IllegalStateException("missing cloud account")
        }
        when (account) {
            is Outcome.Success -> CloudAuthResult.Success(
                account.value.toSession(instance, environment),
            )

            is Outcome.Unconfirmed -> CloudAuthResult.Unconfirmed(account.failure)
            is Outcome.Failure -> if (account.failure.code == "expired") {
                CloudAuthResult.Expired
            } else {
                CloudAuthResult.Rejected(account.failure.code)
            }

            Outcome.Cancelled -> CloudAuthResult.Cancelled
        }
    } catch (error: Throwable) {
        if (error is kotlinx.coroutines.CancellationException) throw error
        val failure = error.toCoreFailure()
        if (failure.retryable) CloudAuthResult.Unconfirmed(failure)
        else CloudAuthResult.Rejected(failure.code)
    }

    override suspend fun cancel(instance: InstanceId, attemptId: AttemptId): Outcome<Unit> =
        outcomeOf {
            owner.appController().dispatch(AppAction.CloudAuthCancel)
            store.clearPending(instance)
        }

    override suspend fun currentSession(instance: InstanceId): Outcome<CloudSession?> = suspendOutcome {
        owner.appController().cloudSnapshot()?.account
            ?.toSession(instance, owner.currentCloudEnvironment())
    }
}


internal class ProfileAdapter(private val owner: AndroidCore) : ProfilePort {
    override suspend fun list(): Outcome<List<Profile>> = outcomeOf {
        owner.appConfig().instances.map { profileFor(owner, it) }
    }

    override suspend fun active(): Outcome<Profile?> = outcomeOf {
        val document = owner.appConfig()
        document.instances.firstOrNull { it.id == document.app.activeInstanceId }
            ?.let { profileFor(owner, it) }
    }

    override suspend fun validate(profile: Profile): Outcome<ProfileValidation> = outcomeOf {
        val id = profile.instance.value
        if (!id.matches(Regex("[a-z0-9][a-z0-9_-]{0,63}"))) {
            ProfileValidation.Invalid("invalid_instance_id")
        } else {
            val seen = owner.appConfig().instances.any { it.id == id }
            ProfileValidation.Valid(profile.copy(active = seen && owner.activeInstance.value == id))
        }
    }

    override suspend fun save(profile: Profile): Outcome<Profile> = suspendOutcome {
        val input = InstanceInput(
            id = profile.instance.value,
            service = if (profile.kind == InstanceKind.Standalone) "standalone" else "whaleReinCloud",
            environment = if (profile.kind == InstanceKind.Cloud) "production" else null,
            dataDir = "instances/${profile.instance.value}/data",
            standaloneCaPem = null,
            cloudCaPem = null,
        )
        appConfigValidateInstance(owner.appConfigPath, input)
        val document = appConfigSaveInstance(owner.appConfigPath, input)
        profileFor(owner, document.instances.first { it.id == profile.instance.value })
    }

    override suspend fun activate(instance: InstanceId): Outcome<ProfileActivation> = suspendOutcome {
        val before = owner.appConfig()
        val previous = before.instances.firstOrNull { it.id == before.app.activeInstanceId }
        val document = appConfigSetActive(owner.appConfigPath, instance.value)
        val active = document.instances.first { it.id == instance.value }
        owner.switchTo(instance)
        ProfileActivation(
            active = profileFor(owner, active),
            previous = previous?.let { profileFor(owner, it) },
        )
    }

    override suspend fun remove(instance: InstanceId): Outcome<Unit> = suspendOutcome {
        appConfigRemoveInstance(owner.appConfigPath, instance.value)
    }

    override suspend fun credentialState(instance: InstanceId): CredentialState {
        val view = owner.appConfig().instances.firstOrNull { it.id == instance.value }
            ?: return CredentialState.Invalid("not_found")
        return try {
            val instanceRoot = File(view.configPath).parentFile ?: File(view.dataDir)
            val store = AndroidSecretStore.create(instanceRoot)
            if (store.load("cloud-app-session") == null) CredentialState.Absent else CredentialState.Present
        } catch (_: SecretStoreException.Unavailable) {
            CredentialState.Unavailable
        } catch (_: SecretStoreException.Failed) {
            CredentialState.Invalid("secret_invalid")
        } catch (_: Exception) {
            CredentialState.Unavailable
        }
    }

    override suspend fun storageScope(instance: InstanceId): Outcome<ProfileStorageScope> =
        Outcome.Success(ProfileStorageScope(instance, backupExcluded = true))
}

internal class DirectoryAdapter(private val owner: AndroidCore) : DirectoryPort {
    override suspend fun list(instance: InstanceId): Outcome<List<DirectoryHostView>> = suspendOutcome {
        owner.appController().dispatch(AppAction.CloudDirectory)
        owner.appController().cloudSnapshot()?.directory.orEmpty().map { host ->
            DirectoryHostView(
                hostId = HostId(host.hostId),
                label = host.displayName,
                online = host.online,
                // Core owns the grant classification; the legacy
                // `enrollmentState`/`deviceAccess` strings stay only for the
                // CLI JSON and are never parsed by a shell.
                availability = when {
                    host.access is CloudHostAccess.Authorized -> HostAvailability.Ready
                    !host.enrolled -> HostAvailability.NoGrant
                    host.online -> HostAvailability.Unknown
                    else -> HostAvailability.Offline
                },
                connectable = host.enrolled,
                agentCount = host.agentCount,
                connectedClients = host.connectedClients,
                summaryObservedAtMillis = host.summaryObservedAtUnixMs,
                summaryStale = host.summaryStale,
            )
        }
    }

    override suspend fun connect(
        instance: InstanceId,
        hostId: HostId,
    ): Outcome<HostConnection> = suspendOutcome {
        owner.appController().dispatch(AppAction.ConnectCloud(hostId.value))
        val cloud = owner.appController().cloudSnapshot()
        val result = cloud?.lastConnect ?: throw IllegalStateException("missing connect result")
        val session = cloud.account?.toSession(instance, owner.currentCloudEnvironment())
            ?: throw IllegalStateException("missing account")
        HostConnection(
            host = DirectoryHostView(
                hostId = HostId(result.hostId),
                label = result.hostId,
                online = true,
                availability = HostAvailability.Ready,
                connectable = true,
            ),
            session = session,
        )
    }

    override suspend fun selectDefault(
        instance: InstanceId,
        hostId: HostId,
    ): Outcome<HostSelection> = suspendOutcome {
        owner.appController().dispatch(AppAction.SelectDefaultHost(hostId.value))
        HostSelection(hostId)
    }

    override suspend fun currentSession(instance: InstanceId): Outcome<CloudSession?> = suspendOutcome {
        owner.appController().cloudSnapshot()?.account
            ?.toSession(instance, owner.currentCloudEnvironment())
    }
}

internal class PairingAdapter(private val owner: AndroidCore) : PairingPort {
    private data class ReviewedInvitation(
        val hostId: String,
        val fingerprint: String,
        val displayFingerprint: String,
    )

    private val reviewed = mutableMapOf<InstanceId, ReviewedInvitation>()

    override suspend fun reviewInvitation(encoded: String): Outcome<StandaloneInvitation> = suspendOutcome {
        val instance = owner.activeInstance
        val controller = owner.appController()
        controller.dispatch(AppAction.PairingStart(encoded))
        // Pairing dispatch returns before Core confirms the Host; the prompt
        // arrives in the shell projection, so wait for it here.
        val pairing = awaitPairing(controller) { it.prompt != null || it.outcome != null }
        val prompt = pairing.prompt
            ?: throw pairingFailure(pairing.outcome?.code)
        reviewed[instance] = ReviewedInvitation(
            hostId = prompt.hostId,
            fingerprint = prompt.fingerprint,
            displayFingerprint = prompt.fingerprintDisplay,
        )
        StandaloneInvitation(
            hostLabel = prompt.hostId,
            fingerprint = prompt.fingerprintDisplay,
            caRequired = true,
        )
    }

    override suspend fun checkFingerprint(
        instance: InstanceId,
        presented: String,
    ): Outcome<FingerprintCheck> {
        // A review belongs to exactly the profile that started it. Comparing
        // against another profile's invitation, or any non-blank text, would
        // report a pin the user never reviewed.
        val invitation = reviewed[instance] ?: return Outcome.Success(FingerprintCheck.Mismatch)
        val matches = fingerprintMatches(
            presented,
            listOf(invitation.fingerprint, invitation.displayFingerprint),
        )
        return Outcome.Success(
            if (matches) FingerprintCheck.Match else FingerprintCheck.Mismatch,
        )
    }

    override suspend fun importCa(instance: InstanceId, pem: String): Outcome<CaImportState> {
        if (instance != owner.activeInstance) {
            return Outcome.Success(CaImportState.Rejected("ca_scope_mismatch"))
        }
        val record = owner.appConfig().instances.firstOrNull { it.id == instance.value }
            ?: return Outcome.Success(CaImportState.Rejected("instance_unknown"))
        if (record.service != "standalone") {
            return Outcome.Success(CaImportState.Rejected("ca_scope_mismatch"))
        }
        if (pem.isBlank() || !pem.contains("-----BEGIN CERTIFICATE-----")) {
            return Outcome.Success(CaImportState.Rejected("ca_invalid"))
        }
        return try {
            // Route the selected CA through Core's own validated config path,
            // then reopen the instance so pairing uses the applied bundle.
            appConfigSaveInstance(
                owner.appConfigPath,
                InstanceInput(
                    id = record.id,
                    service = "standalone",
                    environment = null,
                    dataDir = "instances/${record.id}/data",
                    standaloneCaPem = pem,
                    cloudCaPem = null,
                ),
            )
            owner.reloadActive(instance)
            Outcome.Success(CaImportState.Ready(instance))
        } catch (error: Throwable) {
            if (error is kotlinx.coroutines.CancellationException) throw error
            Outcome.Success(CaImportState.Rejected(error.toCoreFailure().code))
        }
    }

    override suspend fun decide(instance: InstanceId, accept: Boolean): Outcome<PairingResult> =
        suspendOutcome {
            val invitation = reviewed[instance]
            if (invitation == null) {
                return@suspendOutcome PairingResult.Rejected("invitation_missing")
            }
            val controller = owner.appController()
            val expected = invitation.fingerprint.lowercase().takeIf {
                it.length == 64 && it.all { character -> character.isDigit() || character in 'a'..'f' }
            }
            controller.dispatch(AppAction.PairingDecide(accept, expected))
            if (!accept) {
                reviewed.remove(instance)
                return@suspendOutcome PairingResult.Rejected("declined")
            }
            // The decision releases Core's synchronous callback; the terminal
            // outcome arrives through the shell projection.
            val pairing = awaitPairing(controller, PAIRING_COMPLETION_MILLIS) {
                it.outcome != null
            }
            reviewed.remove(instance)
            val hostId = pairing.outcome?.hostId
            if (hostId != null) {
                PairingResult.Success(HostRef(instance, HostId(hostId)))
            } else {
                PairingResult.Rejected(pairing.outcome?.code ?: "pairing_incomplete")
            }
        }

    override suspend fun lanPermission(): LanPermissionState = LanPermissionState.NotRequired

    override suspend fun requestLanPermission(): LanPermissionState = LanPermissionState.NotRequired

    override suspend fun validateTarget(
        instance: InstanceId,
        target: StandaloneTarget,
    ): Outcome<TransportValidation> = outcomeOf {
        when (val policy = com.whalerein.android.corebridge.trust.TlsPolicy.validateStandaloneTarget(target.url)) {
            com.whalerein.android.corebridge.trust.TlsPolicy.Result.Accepted ->
                TransportValidation.Valid
            is com.whalerein.android.corebridge.trust.TlsPolicy.Result.Rejected ->
                TransportValidation.Rejected(policy.code)
        }
    }

    /** Poll the shared shell until the pairing attempt reaches [predicate]. */
    private suspend fun awaitPairing(
        controller: AppControllerBridge,
        timeoutMillis: Long = PAIRING_PROMPT_MILLIS,
        predicate: (PairingSnapshot) -> Boolean,
    ): PairingSnapshot {
        val deadline = System.currentTimeMillis() + timeoutMillis
        while (System.currentTimeMillis() < deadline) {
            val pairing = controller.shellSnapshot()?.pairing
            if (pairing != null && predicate(pairing)) return pairing
            kotlinx.coroutines.delay(PAIRING_POLL_MILLIS)
        }
        // Never leave an attempt running after its caller gave up.
        controller.dispatch(AppAction.PairingCancel)
        throw BridgeFailure.Timeout("pairing did not settle")
    }

    /** Preserve the typed Core failure for a terminal pairing outcome. */
    private fun pairingFailure(code: String?): Throwable = when (code) {
        "timeout" -> BridgeFailure.Timeout("pairing timed out")
        "cancelled" -> BridgeFailure.Cancelled("pairing cancelled")
        "invalid_argument", "invalid_input" -> BridgeFailure.InvalidInput("invalid invitation")
        "not_paired" -> BridgeFailure.NotPaired("not paired")
        "revoked" -> BridgeFailure.Revoked("pairing revoked")
        "conflict" -> BridgeFailure.Conflict("pairing conflict")
        "host_offline" -> BridgeFailure.HostOffline("Host offline")
        "unavailable" -> BridgeFailure.Unavailable("pairing unavailable")
        "host_fingerprint_mismatch", "security_error" ->
            BridgeFailure.Security("Host fingerprint mismatch")
        "internal", "internal_error" -> BridgeFailure.Internal("pairing failed")
        null -> BridgeFailure.Internal("pairing produced no prompt")
        else -> BridgeFailure.Conflict("pairing rejected: $code")
    }

    private companion object {
        /** Prompt window plus controller bookkeeping; the controller owns 20 s. */
        const val PAIRING_PROMPT_MILLIS = 30_000L
        const val PAIRING_COMPLETION_MILLIS = 610_000L
        const val PAIRING_POLL_MILLIS = 20L
    }
}

internal class StartupAdapter(
    private val owner: AndroidCore,
    private val store: AccessRecordStore,
) : StartupPort {
    override suspend fun recordTarget(session: SessionRef) {
        store.writeTarget(session.host.instance, session)
    }

    override suspend fun restore(instance: InstanceId): Outcome<StartupSnapshot> = suspendOutcome {
        val record = owner.appConfig().instances.firstOrNull { it.id == instance.value }
        val kind = if (record?.service == "standalone") InstanceKind.Standalone else InstanceKind.Cloud
        val lastTarget = store.readTarget(instance)
        val controller = owner.appController()
        try {
            // One cold-start entry point: Core publishes the local cache
            // projection (Hosts, the last/default Host's cached sessions, auth
            // and connection state) before this returns and refreshes the
            // control plane and the Host sessions in the background.
            controller.dispatch(AppAction.Bootstrap)
        } catch (_: Throwable) {
            // A stale shell must not block startup evidence collection.
        }
        val shell = controller.shellSnapshot()
        // The cache projection carries the retained Cloud account, so sign-in
        // evidence is read after Bootstrap rather than from a second read.
        val signedIn = shell?.cloud?.account != null
        val pairedHosts = shell?.hosts?.map { it.hostId }?.toSet()
        var hostRevoked = lastTarget?.let { target ->
            shell?.hosts
                ?.firstOrNull { it.hostId == target.host.hostId.value }
                ?.connection == HostConnectionState.REVOKED
        } ?: false
        var sessionIds: Set<String>? = null
        var cachedSessionIds: Set<String> = emptySet()
        var cachedMessageCount = 0
        if (lastTarget != null && pairedHosts?.contains(lastTarget.host.hostId.value) == true) {
            val hostId = lastTarget.host.hostId.value
            val sessionId = lastTarget.sessionId.value
            // Bootstrap already applied the target Host's cached page, so the
            // snapshot reports whether the inventory came from the Host or the
            // local cache without a second network read. A page still loading is
            // unknown evidence, not an empty live page.
            val list = controller.sessionListSnapshot()
            val inventory = sessionInventoryEvidence(
                targetHostId = hostId,
                snapshotHostId = list?.hostId,
                displayState = list?.displayState
                    ?: com.whalerein.android.corebridge.SessionListDisplayState.LOADING,
                showingCached = list?.showingCached == true,
                sessionIds = list?.rows?.map { it.sessionId }?.toSet().orEmpty(),
            )
            sessionIds = inventory.liveSessionIds
            cachedSessionIds = inventory.cachedSessionIds
            cachedMessageCount = try {
                controller.dispatch(
                    AppAction.LoadCachedMessageCount(
                        AppSessionRef(hostId, sessionId),
                    ),
                )
                controller.shellSnapshot()
                    ?.cachedMessage
                    ?.takeIf { it.session.hostId == hostId && it.session.sessionId == sessionId }
                    ?.count
                    ?.toInt()
                    ?: 0
            } catch (_: Exception) {
                0
            }
        }
        decideStartup(
            StartupRestoreEvidence(
                instance = instance,
                kind = kind,
                signedIn = signedIn,
                pairedHostIds = pairedHosts,
                defaultHostId = shell?.defaultHost,
                lastTarget = lastTarget,
                sessionIds = sessionIds,
                cachedSessionIds = cachedSessionIds,
                cachedMessageCount = cachedMessageCount,
                hostRevoked = hostRevoked,
            ),
        )
    }
}

internal class ExternalEntryAdapter(private val owner: AndroidCore) : ExternalEntryPort {
    override suspend fun currentProfile(): Outcome<Profile?> =
        ProfileAdapter(owner).active()

    override suspend fun authorize(target: ExternalTarget): ExternalAuthorization {
        if (target.profileId != null && target.profileId != owner.activeInstance) {
            return ExternalAuthorization.WrongProfile
        }
        val record = owner.appConfig().instances.firstOrNull { it.id == owner.activeInstance.value }
        val kind = if (record?.service == "standalone") InstanceKind.Standalone else InstanceKind.Cloud
        val controller = owner.appController()
        var shell = controller.shellSnapshot()
        if (shell?.hosts.isNullOrEmpty()) {
            // A hint may arrive before any screen ran the cold-start entry point.
            // Bootstrap publishes the cache projection, so the shell then has
            // the paired Hosts without a control-plane refresh. When the shell is
            // already primed this dispatch is skipped entirely.
            try {
                controller.dispatch(AppAction.Bootstrap)
                shell = controller.shellSnapshot()
            } catch (_: Throwable) {
                // A stale shell must not block startup evidence collection.
            }
        }
        val signedIn = shell?.cloud?.account != null
        val pairedHosts = shell?.hosts?.map { it.hostId }?.toSet()
            ?: return ExternalAuthorization.Unauthorized
        val hostId = target.hostId
        val hostRevoked = hostId?.let { host ->
            shell.hosts
                .firstOrNull { it.hostId == host.value }
                ?.connection == HostConnectionState.REVOKED
        } ?: false
        val hostGrantRevoked = if (kind == InstanceKind.Cloud && hostId != null) {
            try {
                // Cloud state is required for this check, and only for a Cloud
                // profile: Standalone hints never read the account directory.
                controller.dispatch(AppAction.CloudDirectory)
                val grant = controller.cloudSnapshot()?.directory
                    ?.firstOrNull { it.hostId == hostId.value }
                grant == null || grant.access !is CloudHostAccess.Authorized
            } catch (_: Exception) {
                // The directory cannot confirm current authorization, so the
                // hint must not open a conversation.
                true
            }
        } else {
            false
        }
        val sessionIds = if (hostId != null && target.sessionId != null &&
            !hostRevoked && !hostGrantRevoked && hostId.value in pairedHosts
        ) {
            try {
                controller.dispatch(AppAction.LoadSessions(hostId.value))
                controller.sessionListSnapshot()
                    ?.takeIf { it.hostId == hostId.value }
                    ?.rows
                    ?.map { it.sessionId }
                    ?.toSet()
            } catch (_: Throwable) {
                null
            }
        } else {
            null
        }
        return decideExternalAuthorization(
            ExternalAuthorizationEvidence(
                target = target,
                activeInstance = owner.activeInstance,
                kind = kind,
                signedIn = signedIn,
                pairedHostIds = pairedHosts,
                hostRevoked = hostRevoked,
                hostGrantRevoked = hostGrantRevoked,
                sessionIds = sessionIds,
            ),
        )
    }
}
