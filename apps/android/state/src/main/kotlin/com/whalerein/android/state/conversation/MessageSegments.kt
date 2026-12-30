package com.whalerein.android.state.conversation

/**
 * Display grouping for one message body.
 *
 * Core sends blocks in authored order. The transcript renders text, notices and
 * file attachments in place, but needs image attachments grouped: a lone image
 * keeps the inline-image treatment while a run of two or more consecutive
 * images becomes one gallery. Mixed text/image bodies are never reordered, and
 * hidden blocks (for example reasoning while it is off) never create a segment.
 */
sealed interface MessageSegment {
    val key: String

    data class Block(val block: RenderedBlock) : MessageSegment {
        override val key: String get() = "block:${block.blockId}"
    }

    /** Two or more consecutive image attachments rendered as one gallery. */
    data class ImageGallery(val images: List<RenderedAttachment>) : MessageSegment {
        override val key: String
            get() = "gallery:${images.firstOrNull()?.transferKey}:${images.size}"
    }
}

object MessageSegments {
    /**
     * Groups [blocks] for display. Only consecutive image attachments merge; a
     * text, notice or file block always breaks the run.
     */
    fun group(blocks: List<RenderedBlock>): List<MessageSegment> {
        val segments = mutableListOf<MessageSegment>()
        val run = mutableListOf<RenderedBlock>()

        fun flush() {
            if (run.isEmpty()) return
            if (run.size == 1) {
                segments += MessageSegment.Block(run[0])
            } else {
                segments += MessageSegment.ImageGallery(run.mapNotNull { it.attachment })
            }
            run.clear()
        }

        for (block in blocks) {
            if (!block.visible) continue
            val image = block.attachment?.takeIf {
                block.kind == MessageBlockKind.Attachment && it.isImage
            }
            if (image != null) {
                run += block
                continue
            }
            flush()
            segments += MessageSegment.Block(block)
        }
        flush()
        return segments
    }
}

/** Visible-cell count and layout for an inline image gallery. */
enum class AttachmentGalleryLayout {
    Pair,
    Triptych,
    Quad,
}

object AttachmentGallery {
    const val MAXIMUM_VISIBLE: Int = 4

    /** How many cells a gallery of [count] images shows. */
    fun visibleCount(count: Int): Int = count.coerceIn(0, MAXIMUM_VISIBLE)

    /** How many images are hidden behind the `+N` badge. */
    fun overflowCount(count: Int): Int = (count - MAXIMUM_VISIBLE).coerceAtLeast(0)

    /** Layout for a gallery of [count] images; null for zero or one. */
    fun layout(count: Int): AttachmentGalleryLayout? = when {
        count <= 1 -> null
        count == 2 -> AttachmentGalleryLayout.Pair
        count == 3 -> AttachmentGalleryLayout.Triptych
        else -> AttachmentGalleryLayout.Quad
    }
}
