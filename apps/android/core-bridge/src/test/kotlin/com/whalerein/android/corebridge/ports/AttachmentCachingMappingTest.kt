package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.AppAction
import com.whalerein.android.corebridge.AttachmentTransfer
import com.whalerein.android.corebridge.NetworkTier
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.TransferDirection
import com.whalerein.android.corebridge.TransferOrigin
import com.whalerein.android.corebridge.TransferState
import com.whalerein.android.state.attachments.AttachmentCacheState
import com.whalerein.android.state.attachments.AttachmentScope
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.core.SessionRef
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test

class AttachmentCachingMappingTest {
    private val appSession = AppSessionRef("host-1", "session-1")
    private val stateSession = SessionRef(
        HostRef(InstanceId("instance-1"), HostId("host-1")),
        SessionId("session-1"),
    )

    private fun transfer(
        attachmentRef: String = "ref-1",
        cacheKey: String = "content-key",
        state: TransferState = TransferState.RUNNING,
        session: AppSessionRef = appSession,
        received: ULong = 10uL,
        total: ULong = 100uL,
        localPath: String? = null,
        verified: Boolean = false,
    ): AttachmentTransfer = AttachmentTransfer(
        attachmentRef = attachmentRef,
        cacheKey = cacheKey,
        origin = TransferOrigin.AUTO,
        session = session,
        direction = TransferDirection.DOWNLOAD,
        name = "shot.png",
        mediaType = "image/png",
        state = state,
        received = received,
        total = total,
        localPath = localPath,
        verified = verified,
        result = null,
        error = null,
        export = null,
        generation = 1uL,
    )

    @Test
    @DisplayName("android-bridge.attachment network tier maps unmetered as unconstrained")
    fun networkTier() {
        assertEquals(
            NetworkTier.UNCONSTRAINED,
            networkTierFor(connected = true, metered = false),
        )
        // A metered, unvalidated or offline path gets Core's constrained budget.
        assertEquals(NetworkTier.CONSTRAINED, networkTierFor(connected = true, metered = true))
        assertEquals(NetworkTier.CONSTRAINED, networkTierFor(connected = false, metered = false))
    }

    @Test
    @DisplayName("android-bridge.attachment stable key prefers the Host content key")
    fun stableKey() {
        assertEquals("content-key", stableAttachmentKey("content-key", "ref-1"))
        assertEquals("ref-1", stableAttachmentKey("", "ref-1"))
    }

    @Test
    @DisplayName("android-bridge.attachment transfer lookup prefers the cache key")
    fun transferLookup() {
        val transfers = listOf(
            transfer(attachmentRef = "ref-old", cacheKey = "key-1", state = TransferState.COMPLETED),
            transfer(attachmentRef = "ref-new", cacheKey = "key-2"),
        )
        // The content key identifies the bytes even when the occurrence reference
        // the shell holds changed.
        assertEquals(
            "ref-old",
            findAttachmentTransfer(transfers, appSession, "key-1", "ref-new")?.attachmentRef,
        )
        // Old Hosts omit the key; the occurrence reference still resolves.
        assertEquals(
            "ref-new",
            findAttachmentTransfer(
                listOf(transfer(attachmentRef = "ref-new", cacheKey = "")),
                appSession,
                "",
                "ref-new",
            )?.attachmentRef,
        )
        // A transfer for another session never matches.
        assertNull(
            findAttachmentTransfer(
                transfers,
                AppSessionRef("host-1", "session-2"),
                "key-1",
                "ref-old",
            ),
        )
        assertNull(findAttachmentTransfer(transfers, appSession, "missing", "missing"))
    }

    @Test
    @DisplayName("android-bridge.attachment ensure action maps every field")
    fun ensureAction() {
        val scope = AttachmentScope(
            instanceId = InstanceId("instance-1"),
            session = stateSession,
            attachmentId = "ref-1",
            cacheKey = "content-key",
            mediaType = "image/png",
            displayName = "shot.png",
            sizeBytes = 4_096,
        )
        val action = ensureCachedAction(scope, NetworkTier.CONSTRAINED, manual = true)
        assertEquals(appSession, action.session)
        assertEquals("content-key", action.cacheKey)
        assertEquals("ref-1", action.attachmentRef)
        assertEquals("image/png", action.mediaType)
        assertEquals("shot.png", action.name)
        assertEquals(4_096uL, action.size)
        assertEquals(NetworkTier.CONSTRAINED, action.networkTier)
        assertTrue(action.manual)
    }

    @Test
    @DisplayName("android-bridge.attachment transfer maps onto the render cache state")
    fun cachedAttachmentMapping() {
        val queued = transfer(state = TransferState.QUEUED).toCachedAttachment()
        assertEquals(AttachmentCacheState.Queued, queued.state)
        assertEquals("content-key", queued.transferKey)
        assertEquals(10L, queued.receivedBytes)
        assertEquals(100L, queued.totalBytes)

        val running = transfer(state = TransferState.RUNNING)
            .toCachedAttachment()
            .progress
        assertEquals(0.1f, running)

        assertEquals(
            AttachmentCacheState.NeedsManualDownload,
            transfer(state = TransferState.NEEDS_MANUAL_DOWNLOAD).toCachedAttachment().state,
        )
        assertEquals(
            AttachmentCacheState.Failed,
            transfer(state = TransferState.FAILED).toCachedAttachment().state,
        )
        assertEquals(
            AttachmentCacheState.Failed,
            transfer(state = TransferState.CANCELLED).toCachedAttachment().state,
        )

        val completed = transfer(
            state = TransferState.COMPLETED,
            localPath = "/cache/content-key.png",
            verified = true,
        ).toCachedAttachment()
        assertEquals(AttachmentCacheState.Cached, completed.state)
        assertEquals("/cache/content-key.png", completed.localPath)

        // A reclaimed file never surfaces as a verified local path.
        val reclaimed = transfer(state = TransferState.COMPLETED, localPath = "/gone.png")
            .toCachedAttachment(verifyLocalPath = true)
        assertEquals(AttachmentCacheState.Cached, reclaimed.state)
        assertNull(reclaimed.localPath)

        // Old Host payloads fall back to the occurrence reference as identity.
        assertEquals(
            "ref-1",
            transfer(attachmentRef = "ref-1", cacheKey = "").toCachedAttachment().transferKey,
        )
    }

    @Test
    @DisplayName("android-bridge.attachment cache action constructors stay typed")
    fun cancelActionShape() {
        val action = AppAction.CancelQueuedAutoAttachment(
            session = appSession,
            cacheKey = "content-key",
        )
        assertEquals("content-key", action.cacheKey)
    }
}
