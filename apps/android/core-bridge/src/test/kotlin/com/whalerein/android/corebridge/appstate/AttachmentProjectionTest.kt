package com.whalerein.android.corebridge.appstate

import com.whalerein.android.corebridge.AttachmentTransfer
import com.whalerein.android.corebridge.SessionRef as AppSessionRef
import com.whalerein.android.corebridge.TransferDirection
import com.whalerein.android.corebridge.TransferOrigin
import com.whalerein.android.corebridge.TransferState
import com.whalerein.android.state.attachments.AttachmentCacheState
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test

class AttachmentProjectionTest {
    private val session = AppSessionRef("host-1", "session-1")

    private fun transfer(
        cacheKey: String = "content-key",
        attachmentRef: String = "ref-1",
        state: TransferState = TransferState.RUNNING,
        session: AppSessionRef = this.session,
    ): AttachmentTransfer = AttachmentTransfer(
        attachmentRef = attachmentRef,
        cacheKey = cacheKey,
        origin = TransferOrigin.AUTO,
        session = session,
        direction = TransferDirection.DOWNLOAD,
        name = "shot.png",
        mediaType = "image/png",
        state = state,
        received = 5uL,
        total = 10uL,
        localPath = null,
        verified = false,
        result = null,
        error = null,
        export = null,
        generation = 1uL,
    )

    @Test
    @DisplayName("android-bridge.attachment transfers project by stable content key")
    fun projectTransfers() {
        val projected = projectAttachmentTransfers(
            session,
            listOf(
                transfer(),
                transfer(cacheKey = "", attachmentRef = "old-ref"),
                transfer(session = AppSessionRef("host-1", "session-2")),
            ),
        )
        assertEquals(2, projected.size)
        assertTrue(projected.containsKey("content-key"))
        assertTrue(projected.containsKey("old-ref"))
        assertEquals(AttachmentCacheState.Running, projected.getValue("content-key").state)
    }
}
