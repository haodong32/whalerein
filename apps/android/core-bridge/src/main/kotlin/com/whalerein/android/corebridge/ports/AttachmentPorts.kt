package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AndroidCore
import com.whalerein.android.state.attachments.AttachmentAuthorization
import com.whalerein.android.state.attachments.AttachmentAuthorizationPort
import com.whalerein.android.state.attachments.AttachmentDescriptor
import com.whalerein.android.state.attachments.AttachmentFetchRequest
import com.whalerein.android.state.attachments.AttachmentPort
import com.whalerein.android.state.attachments.AttachmentScope
import com.whalerein.android.state.attachments.AttachmentStaging
import com.whalerein.android.state.attachments.StagingHandle
import com.whalerein.android.state.attachments.VerifiedAttachment
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.Outcome
import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AppAttachmentDescriptor
import com.whalerein.android.corebridge.AttachmentTransfer
import com.whalerein.android.corebridge.BlockPayload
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
