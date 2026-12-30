package com.whalerein.android.state.conversation

import com.whalerein.android.state.attachments.AttachmentCacheState
import com.whalerein.android.state.attachments.CachedAttachment

/** The one render state of an inline image attachment. */
sealed interface InlineImageState {
    /** A verified Core-owned file the shell can decode. */
    data class Cached(val localPath: String) : InlineImageState

    /** Core is fetching the bytes; progress is null while unknown. */
    data class Downloading(val progress: Float?) : InlineImageState

    /** Core's tier budget declined the automatic fetch; a tap asks explicitly. */
    data class NeedsManualDownload(val sizeBytes: Long) : InlineImageState

    /** A started transfer failed and an explicit tap retries it. */
    data object Failed : InlineImageState

    /** The Source no longer has the attachment. */
    data object Unavailable : InlineImageState
}

/** Fixed display frame in dp, locked before the decode starts. */
data class InlineImageFrame(val widthDp: Float, val heightDp: Float)

/**
 * Pure inline-image presentation rules.
 *
 * The shell only maps Core's payload plus the live transfer into one render
 * state and one fixed frame; it never decides whether a download should start.
 * [fileExists] is injected so the rules (including self-healing a reclaimed
 * file) stay testable off-device.
 */
object InlineImagePresentation {
    const val MAX_WIDTH_DP: Float = 300f
    const val MIN_HEIGHT_DP: Float = 120f
    const val MAX_HEIGHT_DP: Float = 360f
    const val FALLBACK_ASPECT: Float = 4f / 3f
    const val CORNER_RADIUS_DP: Float = 14f

    /**
     * Maps one attachment and its live Core transfer to the render state.
     *
     * A hydrated `localPath` wins so a relaunch paints the cached image before
     * any transfer exists. A completed transfer whose file the system reclaimed
     * falls back to retry, never to a blank frame.
     */
    fun state(
        attachment: RenderedAttachment,
        transfer: CachedAttachment?,
        fileExists: (String) -> Boolean = { false },
    ): InlineImageState {
        val hydrated = attachment.localPath?.takeIf { it.isNotEmpty() && fileExists(it) }
        if (hydrated != null) return InlineImageState.Cached(hydrated)
        val resolved = transfer ?: return if (attachment.available) {
            InlineImageState.Downloading(progress = null)
        } else {
            InlineImageState.Unavailable
        }
        return when (resolved.state) {
            AttachmentCacheState.Cached -> {
                val path = resolved.localPath?.takeIf { it.isNotEmpty() && fileExists(it) }
                when {
                    path != null -> InlineImageState.Cached(path)
                    attachment.available -> InlineImageState.Failed
                    else -> InlineImageState.Unavailable
                }
            }
            AttachmentCacheState.Queued,
            AttachmentCacheState.Running,
            -> InlineImageState.Downloading(resolved.progress)
            AttachmentCacheState.NeedsManualDownload ->
                InlineImageState.NeedsManualDownload(
                    resolved.sizeBytes.coerceAtLeast(attachment.size),
                )
            AttachmentCacheState.Failed -> if (attachment.available) {
                InlineImageState.Failed
            } else {
                InlineImageState.Unavailable
            }
            AttachmentCacheState.Unavailable, AttachmentCacheState.Idle -> when {
                attachment.available -> InlineImageState.Failed
                else -> InlineImageState.Unavailable
            }
        }
    }

    /**
     * Fixed display frame: width capped at [MAX_WIDTH_DP], natural ratio
     * preserved, height clamped so a wild ratio cannot resize the row after
     * decode. Unknown dimensions fall back to 4:3.
     */
    fun frame(
        attachment: RenderedAttachment,
        availableWidthDp: Float = MAX_WIDTH_DP,
    ): InlineImageFrame {
        val width = availableWidthDp.coerceIn(1f, MAX_WIDTH_DP)
        val ratio = if (attachment.width > 0 && attachment.height > 0) {
            attachment.width.toFloat() / attachment.height.toFloat()
        } else {
            FALLBACK_ASPECT
        }
        val height = (width / ratio).coerceIn(MIN_HEIGHT_DP, MAX_HEIGHT_DP)
        return InlineImageFrame(width, height)
    }

    /**
     * `BitmapFactory` sample size that decodes close to [targetWidthPx].
     *
     * Sampling happens before allocation, so a full-resolution image never
     * enters the heap just to be scaled down afterwards.
     */
    fun sampleSize(width: Int, height: Int, targetWidthPx: Int): Int {
        if (width <= 0 || height <= 0 || targetWidthPx <= 0) return 1
        var sample = 1
        while (width / (sample * 2) >= targetWidthPx) {
            sample *= 2
        }
        return sample
    }
}
