package com.whalerein.android.ui.conversation

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.conversation.RenderedAttachment

private val ThumbnailSize = 48.dp

/**
 * Compact strip of one tool result's attachment parts.
 *
 * Image parts are 48dp thumbnails that open the viewer; file parts stay chips
 * that reuse the existing verified save flow. Manual ensure is dispatched only
 * after a tap, so a folded tool row never starts a background fetch by itself.
 */
@Composable
fun ToolAttachmentStrip(
    attachments: List<RenderedAttachment>,
    transfers: Map<String, CachedAttachment>,
    actions: AttachmentActions,
    onSaveAttachment: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    if (attachments.isEmpty()) return
    val imageAttachments = attachments.filter { it.isImage }
    Row(
        modifier = modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        attachments.forEach { attachment ->
            if (attachment.isImage) {
                AttachmentImageSurface(
                    attachment = attachment,
                    transfer = transfers[attachment.transferKey],
                    actions = actions,
                    viewerImages = imageAttachments,
                    viewerIndex = imageAttachments.indexOfFirst {
                        it.transferKey == attachment.transferKey
                    },
                    modifier = Modifier.size(ThumbnailSize),
                    shape = RoundedCornerShape(8.dp),
                    autoEnsure = false,
                )
            } else {
                ToolFileChip(
                    attachment = attachment,
                    onSave = { onSaveAttachment(attachment.attachmentId) },
                )
            }
        }
    }
}

@Composable
private fun ToolFileChip(attachment: RenderedAttachment, onSave: () -> Unit) {
    Surface(
        shape = RoundedCornerShape(8.dp),
        color = MaterialTheme.colorScheme.surfaceVariant,
        modifier = Modifier.size(width = 160.dp, height = ThumbnailSize),
        onClick = onSave,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                text = attachment.name ?: attachment.attachmentId,
                style = MaterialTheme.typography.labelSmall,
                maxLines = 2,
            )
        }
    }
}
