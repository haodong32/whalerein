package com.whalerein.android.ui.conversation

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.text.format.Formatter
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.whalerein.android.R
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.conversation.AttachmentGallery
import com.whalerein.android.state.conversation.AttachmentGalleryLayout
import com.whalerein.android.state.conversation.InlineImagePresentation
import com.whalerein.android.state.conversation.InlineImageState
import com.whalerein.android.state.conversation.RenderedAttachment
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Intents one rendered attachment exposes to the conversation screen. */
data class AttachmentActions(
    val onEnsureCached: (RenderedAttachment, Boolean) -> Unit = { _, _ -> },
    val onCancelDownload: (RenderedAttachment) -> Unit = {},
    val onCancelQueuedAuto: (RenderedAttachment) -> Unit = {},
    val onOpenViewer: (List<RenderedAttachment>, Int) -> Unit = { _, _ -> },
)

/** Decode target for inline images: the widest inline frame plus density headroom. */
private val DecodeTargetWidth = 320.dp

/**
 * Decode one verified local image with `BitmapFactory` sampling on the IO
 * dispatcher. Sampling happens before allocation, so the full-resolution image
 * never enters the heap just to be scaled down for a row.
 */
internal fun decodeSampledBitmap(path: String, targetWidthPx: Int): Bitmap? {
    val file = File(path)
    if (!file.isFile) return null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(path, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    val options = BitmapFactory.Options().apply {
        inSampleSize = InlineImagePresentation.sampleSize(
            width = bounds.outWidth,
            height = bounds.outHeight,
            targetWidthPx = targetWidthPx,
        )
    }
    return runCatching { BitmapFactory.decodeFile(path, options) }.getOrNull()
}

@Composable
internal fun rememberDecodedBitmap(localPath: String?, targetWidthPx: Int): Bitmap? {
    val decoded by produceState<Bitmap?>(initialValue = null, localPath, targetWidthPx) {
        value = withContext(Dispatchers.IO) {
            localPath?.let { decodeSampledBitmap(it, targetWidthPx) }
        }
    }
    return decoded
}

/** Human byte count through the platform formatter (never a hard-coded format). */
@Composable
internal fun formatAttachmentBytes(bytes: Long): String {
    val context = LocalContext.current
    return remember(bytes) { Formatter.formatShortFileSize(context, bytes) }
}

/**
 * One inline image attachment in authored message order.
 *
 * The frame is locked before the decode starts, so the row never resizes after
 * the bitmap arrives.
 */
@Composable
fun InlineAttachmentImage(
    attachment: RenderedAttachment,
    transfer: CachedAttachment?,
    actions: AttachmentActions,
    modifier: Modifier = Modifier,
) {
    BoxWithConstraints(
        modifier = modifier.fillMaxWidth(),
        contentAlignment = Alignment.Center,
    ) {
        // The frame is derived from the width available before the decode, so
        // the row never resizes when the bitmap arrives.
        val frame = remember(attachment, maxWidth) {
            InlineImagePresentation.frame(attachment, maxWidth.value)
        }
        AttachmentImageSurface(
            attachment = attachment,
            transfer = transfer,
            actions = actions,
            viewerImages = listOf(attachment),
            viewerIndex = 0,
            modifier = Modifier.size(frame.widthDp.dp, frame.heightDp.dp),
            shape = RoundedCornerShape(InlineImagePresentation.CORNER_RADIUS_DP.dp),
        )
    }
}

/**
 * Consecutive image attachments: two side-by-side, three as a main image plus a
 * stacked pair, four or more as a 2x2 grid with a `+N` overflow badge.
 */
@Composable
fun AttachmentGalleryView(
    images: List<RenderedAttachment>,
    transfers: Map<String, CachedAttachment>,
    actions: AttachmentActions,
    modifier: Modifier = Modifier,
) {
    val layout = AttachmentGallery.layout(images.size) ?: return
    val visible = AttachmentGallery.visibleCount(images.size)
    val overflow = AttachmentGallery.overflowCount(images.size)
    val shape = RoundedCornerShape(InlineImagePresentation.CORNER_RADIUS_DP.dp)

    @Composable
    fun cell(index: Int, cellModifier: Modifier) {
        AttachmentImageSurface(
            attachment = images[index],
            transfer = transfers[images[index].transferKey],
            actions = actions,
            viewerImages = images,
            viewerIndex = index,
            modifier = cellModifier,
            shape = shape,
            overflowCount = if (index == visible - 1) overflow else 0,
        )
    }

    when (layout) {
        AttachmentGalleryLayout.Pair -> Row(
            modifier = modifier.fillMaxWidth().height(160.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            for (index in 0 until visible) {
                cell(index, Modifier.weight(1f).fillMaxHeight())
            }
        }

        AttachmentGalleryLayout.Triptych -> Row(
            modifier = modifier.fillMaxWidth().height(220.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            cell(0, Modifier.weight(1.5f).fillMaxHeight())
            Column(
                modifier = Modifier.weight(1f).fillMaxHeight(),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                for (index in 1 until visible) {
                    cell(index, Modifier.fillMaxWidth().weight(1f))
                }
            }
        }

        AttachmentGalleryLayout.Quad -> Column(
            modifier = modifier.fillMaxWidth().height(240.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            for (row in 0 until 2) {
                Row(
                    modifier = Modifier.fillMaxWidth().weight(1f),
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    for (column in 0 until 2) {
                        val index = row * 2 + column
                        if (index < visible) {
                            cell(index, Modifier.weight(1f).fillMaxHeight())
                        }
                    }
                }
            }
        }
    }
}

/** The one cell renderer shared by the inline image and gallery layouts. */
@Composable
internal fun AttachmentImageSurface(
    attachment: RenderedAttachment,
    transfer: CachedAttachment?,
    actions: AttachmentActions,
    viewerImages: List<RenderedAttachment>,
    viewerIndex: Int,
    modifier: Modifier,
    shape: Shape,
    overflowCount: Int = 0,
    /** Tool-result thumbnails stay idle until the user taps them. */
    autoEnsure: Boolean = true,
) {
    val density = LocalDensity.current
    val targetWidthPx = with(density) { DecodeTargetWidth.roundToPx() }
    val state = remember(attachment, transfer) {
        InlineImagePresentation.state(attachment, transfer) { path -> File(path).isFile }
    }
    // The shell only reports the viewport occurrence; Core owns the policy that
    // decides whether the bytes are fetched, queued or left for a manual tap.
    LaunchedEffect(attachment.transferKey) {
        if (autoEnsure && attachment.localPath.isNullOrEmpty()) {
            actions.onEnsureCached(attachment, false)
        }
    }
    DisposableEffect(attachment.transferKey) {
        onDispose { actions.onCancelQueuedAuto(attachment) }
    }

    val cached = state as? InlineImageState.Cached
    val bitmap = rememberDecodedBitmap(cached?.localPath, targetWidthPx)
    val click = when (state) {
        is InlineImageState.Cached -> {
            { actions.onOpenViewer(viewerImages, viewerIndex) }
        }
        is InlineImageState.NeedsManualDownload,
        InlineImageState.Failed,
        -> {
            { actions.onEnsureCached(attachment, true) }
        }
        is InlineImageState.Downloading -> if (autoEnsure) {
            null
        } else {
            { actions.onEnsureCached(attachment, true) }
        }
        else -> null
    }

    Box(
        modifier = modifier
            .clip(shape)
            .background(MaterialTheme.colorScheme.surfaceVariant)
            .border(1.dp, MaterialTheme.colorScheme.outlineVariant, shape)
            .then(if (click != null) Modifier.clickable(onClick = click) else Modifier),
        contentAlignment = Alignment.Center,
    ) {
        when {
            bitmap != null -> Image(
                bitmap = bitmap.asImageBitmap(),
                contentDescription = attachment.name,
                contentScale = ContentScale.Crop,
                modifier = Modifier.fillMaxSize(),
            )
            state is InlineImageState.Cached -> CircularProgressIndicator(
                modifier = Modifier.size(24.dp),
                strokeWidth = 2.dp,
            )
            state is InlineImageState.Downloading -> DownloadPlaceholder(
                progress = state.progress,
                onCancel = { actions.onCancelDownload(attachment) },
            )
            state is InlineImageState.NeedsManualDownload -> AttachmentCapsule(
                label = stringResource(
                    R.string.conversation_attachment_image_download,
                    formatAttachmentBytes(state.sizeBytes),
                ),
                onClick = { actions.onEnsureCached(attachment, true) },
            )
            state is InlineImageState.Failed -> AttachmentCapsule(
                label = stringResource(R.string.conversation_attachment_image_retry),
                onClick = { actions.onEnsureCached(attachment, true) },
            )
            else -> Text(
                text = stringResource(R.string.conversation_attachment_image_unavailable),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(8.dp),
            )
        }
        if (overflowCount > 0) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.45f)),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = stringResource(
                        R.string.conversation_attachment_gallery_overflow,
                        overflowCount,
                    ),
                    style = MaterialTheme.typography.titleLarge,
                    color = Color.White,
                )
            }
        }
    }
}

@Composable
private fun DownloadPlaceholder(progress: Float?, onCancel: () -> Unit) {
    Column(
        modifier = Modifier.padding(8.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        if (progress == null) {
            CircularProgressIndicator(modifier = Modifier.size(24.dp), strokeWidth = 2.dp)
        } else {
            CircularProgressIndicator(
                progress = { progress },
                modifier = Modifier.size(24.dp),
                strokeWidth = 2.dp,
            )
        }
        Text(
            text = stringResource(R.string.conversation_attachment_image_cancel),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.primary,
            modifier = Modifier.clickable(onClick = onCancel).padding(4.dp),
        )
    }
}

/** Small rounded action capsule used by the download/retry placeholders. */
@Composable
internal fun AttachmentCapsule(label: String, onClick: () -> Unit) {
    Surface(
        shape = RoundedCornerShape(50),
        color = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        modifier = Modifier.clickable(onClick = onClick),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium,
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
        )
    }
}
