package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.state.attachments.AttachmentAuthorization
import com.whalerein.android.state.attachments.AttachmentAuthorizationPort
import com.whalerein.android.state.attachments.AttachmentCacheState
import com.whalerein.android.state.attachments.AttachmentCaching
import com.whalerein.android.state.attachments.AttachmentDescriptor
import com.whalerein.android.state.attachments.AttachmentFetchRequest
import com.whalerein.android.state.attachments.AttachmentPort
import com.whalerein.android.state.attachments.AttachmentScope
import com.whalerein.android.state.attachments.AttachmentStaging
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.attachments.StagingHandle
import com.whalerein.android.state.attachments.VerifiedAttachment
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppAttachmentDescriptor
import com.whalerein.android.corebridge.AttachmentTransfer
import com.whalerein.android.corebridge.BlockPayload
import com.whalerein.android.corebridge.NetworkTier
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.TransferState
import java.io.File
import java.security.MessageDigest
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

internal class AttachmentAdapter(private val owner: AndroidCore) : AttachmentPort {
    override suspend fun describe(scope: AttachmentScope): Outcome<AttachmentDescriptor> = outcomeOf {
        resolveDescriptor(scope)
            ?: throw com.whalerein.android.corebridge.BridgeFailure.NotFound("attachment not found")
    }

    /**
     * Resolve one attachment from the shared projection.
     *
     * The attachment store already carries every descriptor the shell asked
     * for and the conversation store carries the Host-reported block payload,
     * so the shell does not re-read the message cache or re-derive attachment
     * semantics. A reference that is no longer in the loaded window is read
     * once through `DescribeAttachment`; its result is then part of the
     * attachment snapshot.
     */
    private suspend fun resolveDescriptor(scope: AttachmentScope): AttachmentDescriptor? {
        findDescriptor(scope)?.let { return it }
        return withContext(Dispatchers.IO) {
            runCatching {
                owner.appController().dispatch(
                    AppAction.DescribeAttachment(
                        session = AppSessionRef(
                            scope.session.host.hostId.value,
                            scope.session.sessionId.value,
                        ),
                        attachmentRef = scope.attachmentId,
                    ),
                )
                findDescriptor(scope)
            }.getOrNull()
        }
    }

    /**
     * Resolve attachment metadata from the shared attachment and conversation
     * snapshots.
     */
    private fun findDescriptor(scope: AttachmentScope): AttachmentDescriptor? {
        val hostId = scope.session.host.hostId.value
        val sessionId = scope.session.sessionId.value
        val described = owner.appController()
            .attachmentsSnapshot()
            ?.descriptors
            ?.firstOrNull { descriptor ->
                descriptor.session.hostId == hostId &&
                    descriptor.session.sessionId == sessionId &&
                    descriptor.attachmentRef == scope.attachmentId
            }
            ?.toState(scope)
        if (described != null) return described
        val conversation = owner.appController().conversationSnapshot() ?: return null
        if (conversation.session?.hostId != hostId ||
            conversation.session?.sessionId != sessionId
        ) {
            return null
        }
        for (item in conversation.timeline) {
            for (block in item.blocks) {
                val attachment = block.payload as? BlockPayload.Attachment ?: continue
                if (attachment.reference != scope.attachmentId) continue
                if (!attachment.available) continue
                return AttachmentDescriptor(
                    attachmentId = attachment.reference,
                    displayName = attachment.name,
                    mediaType = attachment.mediaType,
                    sizeBytes = attachment.size.toLong(),
                    available = attachment.available,
                )
            }
        }
        return null
    }

    private fun AppAttachmentDescriptor.toState(scope: AttachmentScope): AttachmentDescriptor =
        AttachmentDescriptor(
            attachmentId = scope.attachmentId,
            displayName = name,
            mediaType = mediaType,
            sizeBytes = size.toLong(),
            available = available,
        )

    override suspend fun fetch(request: AttachmentFetchRequest): Outcome<VerifiedAttachment> = outcomeOf {
        val scope = request.scope
        val descriptor = resolveDescriptor(scope)
            ?: throw com.whalerein.android.corebridge.BridgeFailure.NotFound("attachment not found")
        val directory = File(
            owner.context.filesDir,
            "attachments/${scope.instanceId.value}/${scope.session.host.hostId.value}",
        ).apply { mkdirs() }
        val destination = File(directory, UUID.randomUUID().toString())
        val session = AppSessionRef(
            scope.session.host.hostId.value,
            scope.session.sessionId.value,
        )
        val bridge = owner.appController()
        bridge.dispatch(
            AppAction.BeginAttachmentDownload(
                session = session,
                attachmentRef = scope.attachmentId,
                destination = destination.absolutePath,
                fileName = descriptor.displayName,
                overwrite = false,
                mediaType = descriptor.mediaType ?: "application/octet-stream",
                name = descriptor.displayName,
            ),
        )
        val deadline = minOf(
            request.deadlineAtEpochMillis,
            System.currentTimeMillis() + 120_000,
        )
        var transfer = waitTransfer(session, scope.attachmentId, deadline)
        if (!transfer.isTerminal()) {
            bridge.dispatch(AppAction.CancelAttachment(session, scope.attachmentId))
            destination.delete()
            throw com.whalerein.android.corebridge.BridgeFailure.Unavailable(
                "attachment_transfer_timeout",
            )
        }
        val download = transfer.result
        if (transfer.state != TransferState.COMPLETED || download == null || !download.verified) {
            destination.delete()
            throw com.whalerein.android.corebridge.BridgeFailure.Unavailable(
                transfer.error?.code?.wireName() ?: "attachment_transfer_failed",
            )
        }
        val file = File(download.path)
        val bytes = file.readBytes()
        val digest = MessageDigest.getInstance("SHA-256").digest(bytes)
            .joinToString("") { "%02x".format(it) }
        file.delete()
        if (digest != download.sha256.lowercase()) {
            throw com.whalerein.android.corebridge.BridgeFailure.Security("attachment integrity failed")
        }
        VerifiedAttachment(
            descriptor = descriptor.copy(sizeBytes = bytes.size.toLong()),
            bytes = bytes,
            sha256 = digest,
        )
    }

    /**
     * Wait for the shared projection to reach a terminal transfer state.
     *
     * The action blocks on the controller side only for its bounded budget, so
     * the loop also observes the caller's deadline and never polls a closed
     * conversation.
     */
    private suspend fun waitTransfer(
        session: AppSessionRef,
        attachmentRef: String,
        deadline: Long,
    ): AttachmentTransfer {
        var transfer = findTransfer(session, attachmentRef)
            ?: throw com.whalerein.android.corebridge.BridgeFailure.NotFound("attachment not found")
        while (!transfer.isTerminal() && System.currentTimeMillis() < deadline) {
            val remaining = (deadline - System.currentTimeMillis()).coerceAtLeast(1)
            val waitMs = remaining.coerceAtMost(5_000)
            owner.appController().dispatch(
                AppAction.AttachmentTransfer(session, attachmentRef, waitMs.toULong()),
            )
            transfer = findTransfer(session, attachmentRef) ?: transfer
        }
        return transfer
    }

    private fun findTransfer(session: AppSessionRef, attachmentRef: String): AttachmentTransfer? =
        owner.appController().attachmentsSnapshot()
            ?.transfers
            ?.firstOrNull { it.session == session && it.attachmentRef == attachmentRef }

    private fun AttachmentTransfer.isTerminal(): Boolean =
        state == TransferState.COMPLETED ||
            state == TransferState.FAILED ||
            state == TransferState.CANCELLED
}

/**
 * Core-owned attachment cache adapter.
 *
 * The shell never decides whether a fetch starts: it only forwards the content
 * identity, the OS network tier and whether the user tapped explicitly. Core
 * owns the thresholds, the queue, dedupe and the manual bypass.
 */
internal class AttachmentCachingAdapter(
    private val owner: AndroidCore,
    private val networkTier: NetworkTierSource = AndroidNetworkTierSource(owner.context),
) : AttachmentCaching {
    override suspend fun ensureCached(scope: AttachmentScope, manual: Boolean): Outcome<Unit> =
        suspendOutcome {
            owner.appController().dispatch(
                ensureCachedAction(scope, networkTier.current(), manual),
            )
        }

    override suspend fun cancelQueuedAuto(scope: AttachmentScope): Outcome<Unit> =
        suspendOutcome {
            owner.appController().dispatch(
                AppAction.CancelQueuedAutoAttachment(
                    session = scope.toAppSessionRef(),
                    cacheKey = stableAttachmentKey(scope.cacheKey, scope.attachmentId),
                ),
            )
        }

    override suspend fun cached(scope: AttachmentScope): Outcome<CachedAttachment?> =
        suspendOutcome {
            owner.appController()
                .attachmentsSnapshot()
                ?.transfers
                .orEmpty()
                .let { transfers ->
                    findAttachmentTransfer(
                        transfers = transfers,
                        session = scope.toAppSessionRef(),
                        cacheKey = scope.cacheKey,
                        attachmentRef = scope.attachmentId,
                    )
                }
                ?.toCachedAttachment(verifyLocalPath = true)
        }
}

/**
 * Stable content identity Core uses for the cached bytes: the Host content key
 * when present, otherwise the occurrence reference for an older Host.
 */
internal fun stableAttachmentKey(cacheKey: String, attachmentRef: String): String =
    if (cacheKey.isEmpty()) attachmentRef else cacheKey

/**
 * Find one transfer by its stable content key first, then by the occurrence
 * reference the shell last saw. Core stores an empty `cacheKey` when the two
 * identities coincide, so both fallbacks resolve the same row.
 */
internal fun findAttachmentTransfer(
    transfers: List<AttachmentTransfer>,
    session: AppSessionRef,
    cacheKey: String,
    attachmentRef: String,
): AttachmentTransfer? {
    val key = stableAttachmentKey(cacheKey, attachmentRef)
    transfers.firstOrNull {
        it.session == session && stableAttachmentKey(it.cacheKey, it.attachmentRef) == key
    }?.let { return it }
    return transfers.firstOrNull { it.session == session && it.attachmentRef == attachmentRef }
}

/** Map one Core transfer onto the render-facing cache state. */
internal fun AttachmentTransfer.toCachedAttachment(
    verifyLocalPath: Boolean = false,
): CachedAttachment {
    val state = when (this.state) {
        TransferState.QUEUED -> AttachmentCacheState.Queued
        TransferState.RUNNING -> AttachmentCacheState.Running
        TransferState.COMPLETED -> AttachmentCacheState.Cached
        TransferState.NEEDS_MANUAL_DOWNLOAD -> AttachmentCacheState.NeedsManualDownload
        TransferState.FAILED, TransferState.CANCELLED -> AttachmentCacheState.Failed
    }
    val verifiedPath = localPath
        ?.takeIf { it.isNotEmpty() && (!verifyLocalPath || File(it).isFile) }
        ?.takeIf { state == AttachmentCacheState.Cached }
    return CachedAttachment(
        transferKey = stableAttachmentKey(cacheKey, attachmentRef),
        state = state,
        localPath = verifiedPath,
        receivedBytes = received.toLong(),
        totalBytes = total.toLong(),
        failureCode = error?.code?.wireName(),
    )
}

/** Pure mapping from one attachment scope to Core's ensure intent. */
internal fun ensureCachedAction(
    scope: AttachmentScope,
    networkTier: NetworkTier,
    manual: Boolean,
): AppAction.EnsureAttachmentCached = AppAction.EnsureAttachmentCached(
    session = scope.toAppSessionRef(),
    cacheKey = scope.cacheKey,
    attachmentRef = scope.attachmentId,
    mediaType = scope.mediaType,
    name = scope.displayName,
    size = scope.sizeBytes.coerceAtLeast(0).toULong(),
    networkTier = networkTier,
    manual = manual,
)

private fun AttachmentScope.toAppSessionRef(): AppSessionRef =
    AppSessionRef(session.host.hostId.value, session.sessionId.value)

internal class AttachmentStagingAdapter(private val owner: AndroidCore) : AttachmentStaging {
    private fun root(instance: InstanceId): File =
        File(owner.context.filesDir, "attachments/staging/${instance.value}").apply { mkdirs() }

    private fun file(handle: StagingHandle): File =
        File(root(handle.instanceId), "${handle.operationId}-${handle.displayName.replace('/', '_')}")

    override suspend fun stage(
        scope: AttachmentScope,
        operationId: String,
        descriptor: AttachmentDescriptor,
        bytes: ByteArray,
    ): Outcome<StagingHandle> = withContext(Dispatchers.IO) {
        outcomeOf {
            val handle = StagingHandle(
                instanceId = scope.instanceId,
                operationId = operationId,
                processId = owner.processId,
                token = UUID.randomUUID().toString(),
                displayName = descriptor.displayName,
                sizeBytes = bytes.size.toLong(),
            )
            file(handle).writeBytes(bytes)
            handle
        }
    }

    override suspend fun read(handle: StagingHandle): Outcome<ByteArray> = withContext(Dispatchers.IO) {
        outcomeOf {
            val file = file(handle)
            if (!file.isFile) throw com.whalerein.android.corebridge.BridgeFailure.NotFound("staged file")
            file.readBytes()
        }
    }

    override suspend fun exists(handle: StagingHandle): Boolean = file(handle).isFile

    override suspend fun discard(handle: StagingHandle) {
        file(handle).delete()
    }

    override suspend fun discardInstance(instanceId: InstanceId): Int = withContext(Dispatchers.IO) {
        var removed = 0
        root(instanceId).listFiles()?.forEach { if (it.delete()) removed += 1 }
        removed
    }

    override suspend fun discardProcessesBefore(processId: String): Int = withContext(Dispatchers.IO) {
        var removed = 0
        File(owner.context.filesDir, "attachments/staging").listFiles()?.forEach { instance ->
            instance.listFiles()?.forEach { file ->
                if (!file.name.startsWith(processId) && file.delete()) removed += 1
            }
        }
        removed
    }
}

internal class AttachmentAuthorizationAdapter(private val owner: AndroidCore) :
    AttachmentAuthorizationPort {
    override suspend fun current(scope: AttachmentScope): Outcome<AttachmentAuthorization> = outcomeOf {
        val bridge = owner.appController()
        bridge.dispatch(
            AppAction.LoadSessionDetails(
                AppSessionRef(scope.session.host.hostId.value, scope.session.sessionId.value),
            ),
        )
        val capabilities = bridge.sessionManagementSnapshot()?.details?.capabilities
        val authorized = capabilities?.attachments == true
        AttachmentAuthorization(
            authorized = authorized,
            reasonCode = if (authorized) null else "capability_missing",
        )
    }
}
