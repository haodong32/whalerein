package com.whalerein.android.ui.conversation

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.rememberTransformableState
import androidx.compose.foundation.gestures.transformable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.whalerein.android.R
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.conversation.InlineImagePresentation
import com.whalerein.android.state.conversation.InlineImageState
import com.whalerein.android.state.conversation.RenderedAttachment
import java.io.File

private const val MIN_ZOOM = 1f
private const val MAX_ZOOM = 4f
private const val DOUBLE_TAP_ZOOM = 2.5f

/**
 * Full-screen image viewer.
 *
 * Pinch and double-tap zoom stay inside 1x..4x; the metadata bar shows the name,
 * intrinsic dimensions and byte size Core reported. Saving delegates to the
 * existing verified save flow, so the viewer never reads or writes attachment
 * bytes itself.
 */
@Composable
fun AttachmentLightboxDialog(
    images: List<RenderedAttachment>,
    initialIndex: Int,
    transfers: Map<String, CachedAttachment>,
    onEnsureCached: (RenderedAttachment, Boolean) -> Unit,
    onSave: (RenderedAttachment) -> Unit,
    onDismiss: () -> Unit,
) {
    if (images.isEmpty()) return
    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Box(modifier = Modifier.fillMaxSize().background(Color.Black)) {
            val pagerState = rememberPagerState(
                initialPage = initialIndex.coerceIn(0, images.lastIndex),
                pageCount = { images.size },
            )
            HorizontalPager(state = pagerState, modifier = Modifier.fillMaxSize()) { page ->
                val attachment = images[page]
                LightboxPage(
                    attachment = attachment,
                    transfer = transfers[attachment.transferKey],
                    onEnsureCached = onEnsureCached,
                )
            }
            val current = images.getOrNull(pagerState.currentPage)
            Row(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .fillMaxWidth()
                    .padding(horizontal = 8.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(onClick = onDismiss) {
                    Text(
                        text = stringResource(R.string.conversation_attachment_viewer_close),
                        color = Color.White,
                    )
                }
                if (images.size > 1) {
                    Text(
                        text = stringResource(
                            R.string.conversation_attachment_viewer_page,
                            pagerState.currentPage + 1,
                            images.size,
                        ),
                        style = MaterialTheme.typography.labelLarge,
                        color = Color.White,
                    )
                }
                TextButton(
                    onClick = { current?.let(onSave) },
                    enabled = current != null,
                ) {
                    Text(
                        text = stringResource(R.string.conversation_attachment_viewer_save),
                        color = Color.White,
                    )
                }
            }
            if (current != null) {
                LightboxMetadata(
                    attachment = current,
                    modifier = Modifier.align(Alignment.BottomCenter),
                )
            }
        }
    }
}

@Composable
private fun LightboxPage(
    attachment: RenderedAttachment,
    transfer: CachedAttachment?,
    onEnsureCached: (RenderedAttachment, Boolean) -> Unit,
) {
    val state = remember(attachment, transfer) {
        InlineImagePresentation.state(attachment, transfer) { path -> File(path).isFile }
    }
    val screenWidthPx = with(LocalDensity.current) {
        LocalConfiguration.current.screenWidthDp.dp.roundToPx()
    }
    val bitmap = rememberDecodedBitmap(
        localPath = (state as? InlineImageState.Cached)?.localPath,
        targetWidthPx = screenWidthPx,
    )
    var scale by remember(attachment.transferKey) { mutableFloatStateOf(1f) }
    var offset by remember(attachment.transferKey) { mutableStateOf(Offset.Zero) }
    val transformable = rememberTransformableState { _, zoomChange, panChange, _ ->
        scale = (scale * zoomChange).coerceIn(MIN_ZOOM, MAX_ZOOM)
        offset = if (scale > MIN_ZOOM) offset + panChange else Offset.Zero
    }
    Box(
        modifier = Modifier
            .fillMaxSize()
            .pointerInput(attachment.transferKey) {
                detectTapGestures(
                    onDoubleTap = {
                        scale = if (scale > MIN_ZOOM) MIN_ZOOM else DOUBLE_TAP_ZOOM
                        offset = Offset.Zero
                    },
                )
            }
            .transformable(transformable),
        contentAlignment = Alignment.Center,
    ) {
        when {
            bitmap != null -> Image(
                bitmap = bitmap.asImageBitmap(),
                contentDescription = attachment.name,
                contentScale = ContentScale.Fit,
                modifier = Modifier
                    .fillMaxSize()
                    .graphicsLayer {
                        scaleX = scale
                        scaleY = scale
                        translationX = offset.x
                        translationY = offset.y
                    },
            )
            state is InlineImageState.Downloading -> CircularProgressIndicator()
            state is InlineImageState.NeedsManualDownload -> AttachmentCapsule(
                label = stringResource(
                    R.string.conversation_attachment_image_download,
                    formatAttachmentBytes(state.sizeBytes),
                ),
                onClick = { onEnsureCached(attachment, true) },
            )
            state is InlineImageState.Failed -> AttachmentCapsule(
                label = stringResource(R.string.conversation_attachment_image_retry),
                onClick = { onEnsureCached(attachment, true) },
            )
            else -> Text(
                text = stringResource(R.string.conversation_attachment_image_unavailable),
                color = Color.White,
            )
        }
    }
}

@Composable
private fun LightboxMetadata(
    attachment: RenderedAttachment,
    modifier: Modifier = Modifier,
) {
    val dimensions = if (attachment.width > 0 && attachment.height > 0) {
        "${attachment.width} × ${attachment.height}"
    } else {
        null
    }
    val bytes = if (attachment.size > 0) formatAttachmentBytes(attachment.size) else null
    Column(
        modifier = modifier
            .fillMaxWidth()
            .background(Color.Black.copy(alpha = 0.55f))
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Text(
            text = attachment.name.orEmpty(),
            style = MaterialTheme.typography.titleSmall,
            color = Color.White,
        )
        val meta = listOfNotNull(dimensions, bytes).joinToString(" · ")
        if (meta.isNotEmpty()) {
            Text(
                text = meta,
                style = MaterialTheme.typography.labelSmall,
                color = Color.White.copy(alpha = 0.75f),
            )
        }
    }
}
