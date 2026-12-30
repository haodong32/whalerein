package com.whalerein.android.state.conversation

import com.whalerein.android.state.attachments.AttachmentCacheState
import com.whalerein.android.state.attachments.AttachmentScope
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.core.HostId
import com.whalerein.android.state.core.HostRef
import com.whalerein.android.state.core.InstanceId
import com.whalerein.android.state.core.SessionId
import com.whalerein.android.state.core.SessionRef
import com.whalerein.android.state.fixtures.conversation.ConversationFixtures
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test

class AttachmentPresentationTest {
    private val cachedPath = "/cache/content-key.png"

    private fun attachment(
        id: String = "att-1",
        cacheKey: String = "content-key",
        mediaType: String = "image/png",
        localPath: String? = null,
        width: Int = 300,
        height: Int = 200,
        size: Long = 42,
        available: Boolean = true,
    ) = RenderedAttachment(
        attachmentId = id,
        name = "shot.png",
        available = available,
        cacheKey = cacheKey,
        width = width,
        height = height,
        localPath = localPath,
        mediaType = mediaType,
        size = size,
    )

    @Test
    @DisplayName("AC-12.attachment cache fields project from the Core block payload")
    fun attachmentFields() {
        val block = ConversationFixtures.block(
            "attachment-1",
            MessageBlockKind.Attachment,
            "shot.png",
            mapOf(
                MessageBlock.FIELD_ATTACHMENT_ID to "att-1",
                MessageBlock.FIELD_ATTACHMENT_NAME to "shot.png",
                MessageBlock.FIELD_ATTACHMENT_AVAILABLE to "true",
                MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE to "image/png",
                MessageBlock.FIELD_ATTACHMENT_SIZE to "42",
                MessageBlock.FIELD_ATTACHMENT_CACHE_KEY to "content-key",
                MessageBlock.FIELD_ATTACHMENT_WIDTH to "300",
                MessageBlock.FIELD_ATTACHMENT_HEIGHT to "200",
                MessageBlock.FIELD_ATTACHMENT_LOCAL_PATH to cachedPath,
            ),
        )
        val rendered = ConversationRenderModel.renderBlock(block)
        val projected = requireNotNull(rendered.attachment)
        assertEquals("att-1", projected.attachmentId)
        assertEquals("shot.png", projected.name)
        assertEquals("image/png", projected.mediaType)
        assertEquals(42L, projected.size)
        assertEquals("content-key", projected.cacheKey)
        assertEquals("content-key", projected.transferKey)
        assertEquals(300, projected.width)
        assertEquals(200, projected.height)
        assertEquals(cachedPath, projected.localPath)
        assertTrue(projected.isImage)
    }

    @Test
    @DisplayName("AC-12.attachment old payload keeps safe defaults")
    fun attachmentDefaults() {
        val block = ConversationFixtures.block(
            "attachment-old",
            MessageBlockKind.Attachment,
            "report.pdf",
            mapOf(MessageBlock.FIELD_ATTACHMENT_NAME to "report.pdf"),
        )
        val projected = requireNotNull(ConversationRenderModel.renderBlock(block).attachment)
        assertTrue(projected.available)
        assertEquals("", projected.cacheKey)
        // The occurrence reference is the fallback content identity.
        assertEquals("attachment-old", projected.transferKey)
        assertEquals("", projected.mediaType)
        assertEquals(0L, projected.size)
        assertEquals(0, projected.width)
        assertEquals(0, projected.height)
        assertNull(projected.localPath)
        assertFalse(projected.isImage)
    }

    @Test
    @DisplayName("AC-12.attachment image predicate follows the media type")
    fun imagePredicate() {
        assertTrue(isImageMediaType("image/png"))
        assertTrue(isImageMediaType("image/jpeg"))
        assertTrue(isImageMediaType("image"))
        assertFalse(isImageMediaType("application/pdf"))
        assertFalse(isImageMediaType(""))
        assertFalse(isImageMediaType("text/plain"))
    }

    @Test
    @DisplayName("AC-12.attachment tool result parts project in order")
    fun toolAttachments() {
        val fields = buildMap {
            put(MessageBlock.FIELD_CALL_ID, "call-1")
            put(MessageBlock.FIELD_TITLE, "read_image")
            put(MessageBlock.FIELD_TOOL_ATTACHMENT_COUNT, "2")
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_ID),
                "tool-ref-1",
            )
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_NAME),
                "first.png",
            )
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE),
                "image/png",
            )
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_CACHE_KEY),
                "tool-key-1",
            )
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_WIDTH),
                "10",
            )
            put(
                MessageBlock.toolAttachmentField(0, MessageBlock.FIELD_ATTACHMENT_HEIGHT),
                "20",
            )
            put(
                MessageBlock.toolAttachmentField(1, MessageBlock.FIELD_ATTACHMENT_ID),
                "tool-ref-2",
            )
            put(
                MessageBlock.toolAttachmentField(1, MessageBlock.FIELD_ATTACHMENT_NAME),
                "log.txt",
            )
            put(
                MessageBlock.toolAttachmentField(1, MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE),
                "text/plain",
            )
            put(
                MessageBlock.toolAttachmentField(1, MessageBlock.FIELD_ATTACHMENT_AVAILABLE),
                "false",
            )
        }
        val block = ConversationFixtures.block(
            "tool-1",
            MessageBlockKind.Tool,
            "read two files",
            fields,
        )
        val projected = ConversationRenderModel.renderBlock(block).toolAttachments
        assertEquals(2, projected.size)
        assertEquals("tool-ref-1", projected[0].attachmentId)
        assertEquals("first.png", projected[0].name)
        assertEquals("tool-key-1", projected[0].transferKey)
        assertEquals(10, projected[0].width)
        assertTrue(projected[0].isImage)
        assertEquals("tool-ref-2", projected[1].attachmentId)
        assertFalse(projected[1].available)
        assertFalse(projected[1].isImage)
    }

    @Test
    @DisplayName("AC-12.attachment tool card carries the result parts")
    fun toolCardAttachments() {
        val state = ConversationState(
            scope = ConversationFixtures.session(),
            generation = 1,
            toolActivities = listOf(
                ToolActivity(
                    callId = "call-1",
                    name = "read_image",
                    state = ToolActivityState.Completed,
                    summary = "done",
                    attachments = listOf(attachment()),
                ),
            ),
        )
        val card = ConversationRenderModel.render(state).items
            .filterIsInstance<RenderedToolItem>()
            .single()
        assertEquals(1, card.attachments.size)
        assertEquals("content-key", card.attachments.single().transferKey)
    }

    @Test
    @DisplayName("AC-12.attachment consecutive image blocks group into a gallery")
    fun segments() {
        val first = imageBlock("img-1", "key-1")
        val second = imageBlock("img-2", "key-2")
        val third = imageBlock("img-3", "key-3")
        val file = ConversationRenderModel.renderBlock(
            ConversationFixtures.block(
                "file-1",
                MessageBlockKind.Attachment,
                "report.pdf",
                mapOf(
                    MessageBlock.FIELD_ATTACHMENT_ID to "file-ref",
                    MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE to "application/pdf",
                ),
            ),
        )
        val text = ConversationRenderModel.renderBlock(
            ConversationFixtures.block("text-1", MessageBlockKind.Text, "hello"),
        )
        val segments = MessageSegments.group(
            listOf(text, first, second, file, third),
        )
        assertEquals(4, segments.size)
        assertEquals(MessageSegment.Block(text), segments[0])
        val gallery = segments[1] as MessageSegment.ImageGallery
        assertEquals(listOf("key-1", "key-2"), gallery.images.map { it.transferKey })
        assertEquals("gallery:key-1:2", gallery.key)
        assertEquals(file.blockId, (segments[2] as MessageSegment.Block).block.blockId)
        // A lone image stays a plain block, never a gallery.
        assertEquals(
            "img-3",
            (segments[3] as MessageSegment.Block).block.blockId,
        )
    }

    @Test
    @DisplayName("AC-12.attachment hidden blocks never create segments")
    fun hiddenBlocks() {
        val reasoning = ConversationRenderModel.renderBlock(
            ConversationFixtures.block("reason-1", MessageBlockKind.Reasoning, "why"),
        )
        val image = imageBlock("img-1", "key-1")
        val segments = MessageSegments.group(listOf(reasoning, image))
        assertEquals(1, segments.size)
        assertEquals("img-1", (segments.single() as MessageSegment.Block).block.blockId)
    }

    @Test
    @DisplayName("AC-12.attachment gallery layout and overflow counts")
    fun galleryLayout() {
        assertNull(AttachmentGallery.layout(0))
        assertNull(AttachmentGallery.layout(1))
        assertEquals(AttachmentGalleryLayout.Pair, AttachmentGallery.layout(2))
        assertEquals(AttachmentGalleryLayout.Triptych, AttachmentGallery.layout(3))
        assertEquals(AttachmentGalleryLayout.Quad, AttachmentGallery.layout(4))
        assertEquals(AttachmentGalleryLayout.Quad, AttachmentGallery.layout(6))
        assertEquals(4, AttachmentGallery.visibleCount(6))
        assertEquals(2, AttachmentGallery.visibleCount(2))
        assertEquals(0, AttachmentGallery.overflowCount(4))
        assertEquals(2, AttachmentGallery.overflowCount(6))
        assertEquals(3, AttachmentGallery.visibleCount(3))
    }

    @Test
    @DisplayName("AC-12.attachment inline image state follows the Core transfer")
    fun inlineImageState() {
        val hydrated = attachment(localPath = cachedPath)
        assertEquals(
            InlineImageState.Cached(cachedPath),
            InlineImagePresentation.state(hydrated, transfer = null) { it == cachedPath },
        )
        // A reclaimed file falls through to the live transfer.
        assertEquals(
            InlineImageState.Downloading(progress = null),
            InlineImagePresentation.state(hydrated, transfer = null) { false },
        )
        assertEquals(
            InlineImageState.Downloading(0.5f),
            InlineImagePresentation.state(
                attachment(),
                CachedAttachment(
                    transferKey = "content-key",
                    state = AttachmentCacheState.Running,
                    receivedBytes = 50,
                    totalBytes = 100,
                ),
            ),
        )
        assertEquals(
            InlineImageState.NeedsManualDownload(4_096),
            InlineImagePresentation.state(
                attachment(size = 4_096),
                CachedAttachment(
                    transferKey = "content-key",
                    state = AttachmentCacheState.NeedsManualDownload,
                ),
            ),
        )
        assertEquals(
            InlineImageState.Failed,
            InlineImagePresentation.state(
                attachment(),
                CachedAttachment(
                    transferKey = "content-key",
                    state = AttachmentCacheState.Failed,
                    failureCode = "host_offline",
                ),
            ),
        )
        assertEquals(
            InlineImageState.Unavailable,
            InlineImagePresentation.state(attachment(available = false), transfer = null),
        )
        // A completed transfer with a verified path paints the cached image.
        assertEquals(
            InlineImageState.Cached("/cache/other.png"),
            InlineImagePresentation.state(
                attachment(),
                CachedAttachment(
                    transferKey = "content-key",
                    state = AttachmentCacheState.Cached,
                    localPath = "/cache/other.png",
                ),
            ) { it == "/cache/other.png" },
        )
    }

    @Test
    @DisplayName("AC-12.attachment inline frame is locked before decode")
    fun inlineFrame() {
        assertEquals(
            InlineImageFrame(300f, 200f),
            InlineImagePresentation.frame(attachment(width = 300, height = 200)),
        )
        // Unknown intrinsic size falls back to 4:3.
        assertEquals(
            InlineImageFrame(300f, 225f),
            InlineImagePresentation.frame(attachment(width = 0, height = 0)),
        )
        // Extreme landscape/tall ratios clamp the height into 120..360dp.
        assertEquals(
            InlineImageFrame(300f, 120f),
            InlineImagePresentation.frame(attachment(width = 3000, height = 10)),
        )
        assertEquals(
            InlineImageFrame(300f, 360f),
            InlineImagePresentation.frame(attachment(width = 10, height = 3000)),
        )
        assertEquals(
            InlineImageFrame(240f, 160f),
            InlineImagePresentation.frame(
                attachment(width = 300, height = 200),
                availableWidthDp = 240f,
            ),
        )
    }

    @Test
    @DisplayName("AC-12.attachment decode sample size stays below the target width")
    fun sampleSize() {
        assertEquals(1, InlineImagePresentation.sampleSize(0, 100, 300))
        assertEquals(1, InlineImagePresentation.sampleSize(100, 100, 300))
        assertEquals(2, InlineImagePresentation.sampleSize(700, 400, 300))
        assertEquals(4, InlineImagePresentation.sampleSize(1_200, 800, 300))
        assertEquals(8, InlineImagePresentation.sampleSize(2_400, 1_600, 300))
        assertEquals(16, InlineImagePresentation.sampleSize(4_800, 3_200, 300))
    }

    @Test
    @DisplayName("AC-12.attachment scope falls back to the occurrence reference")
    fun scopeTransferKey() {
        val session = SessionRef(HostRef(InstanceId("instance-1"), HostId("host-1")), SessionId("s-1"))
        assertEquals(
            "content-key",
            AttachmentScope(InstanceId("instance-1"), session, "ref-1", cacheKey = "content-key")
                .transferKey,
        )
        assertEquals(
            "ref-1",
            AttachmentScope(InstanceId("instance-1"), session, "ref-1").transferKey,
        )
    }

    private fun imageBlock(blockId: String, cacheKey: String): RenderedBlock =
        ConversationRenderModel.renderBlock(
            ConversationFixtures.block(
                blockId,
                MessageBlockKind.Attachment,
                "image",
                mapOf(
                    MessageBlock.FIELD_ATTACHMENT_ID to "ref-$blockId",
                    MessageBlock.FIELD_ATTACHMENT_NAME to "$blockId.png",
                    MessageBlock.FIELD_ATTACHMENT_MEDIA_TYPE to "image/png",
                    MessageBlock.FIELD_ATTACHMENT_CACHE_KEY to cacheKey,
                    MessageBlock.FIELD_ATTACHMENT_WIDTH to "300",
                    MessageBlock.FIELD_ATTACHMENT_HEIGHT to "200",
                ),
            ),
        )
}
