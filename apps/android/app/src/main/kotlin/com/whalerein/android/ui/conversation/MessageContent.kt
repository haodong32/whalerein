package com.whalerein.android.ui.conversation

import android.content.ClipData
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import com.whalerein.android.R
import com.whalerein.android.state.attachments.CachedAttachment
import com.whalerein.android.state.conversation.MessageBlockKind
import com.whalerein.android.state.conversation.MessageSegment
import com.whalerein.android.state.conversation.MessageSegments
import com.whalerein.android.state.conversation.RenderedAttachment
import com.whalerein.android.state.conversation.RenderedBlock
import com.whalerein.android.state.conversation.RenderedMessageItem
import com.whalerein.android.state.conversation.RenderedNotice
import com.whalerein.android.state.conversation.RenderedPreviewItem
import com.whalerein.android.state.conversation.RenderedToolItem
import com.whalerein.android.state.conversation.RenderedItem
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownCopy
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme
import com.whalerein.streammarkdown.ui.StreamMarkdown
import kotlinx.coroutines.launch

/** Stateless rendering of one conversation item from the render projection. */
@Composable
fun MessageContent(
    item: RenderedItem,
    expandedToolCalls: Set<String>,
    onToggleTool: (String) -> Unit,
    onSaveAttachment: (String) -> Unit = {},
    modifier: Modifier = Modifier,
    attachmentTransfers: Map<String, CachedAttachment> = emptyMap(),
    attachmentActions: AttachmentActions = AttachmentActions(),
) {
    // The Rust Markdown engine builds its language registry on first use (seconds
    // in debug). Warm it off the main thread as soon as a transcript is shown so
    // the cost never lands on the first rendered message. The app root can also
    // call RustMarkdownParser.warmUp() from Application.onCreate; the call is
    // idempotent and safe to race.
    LaunchedEffect(Unit) { RustMarkdownParser.warmUp() }
    when (item) {
        is RenderedMessageItem -> RenderedMessage(
            item = item,
            onSaveAttachment = onSaveAttachment,
            attachmentTransfers = attachmentTransfers,
            attachmentActions = attachmentActions,
            modifier = modifier,
        )
        is RenderedPreviewItem -> RenderedPreview(item, modifier)
        is RenderedToolItem -> ToolCard(
            item = item,
            expanded = item.callId in expandedToolCalls,
            onToggle = { onToggleTool(item.callId) },
            onSaveAttachment = onSaveAttachment,
            attachmentTransfers = attachmentTransfers,
            attachmentActions = attachmentActions,
            modifier = modifier,
        )
    }
}

@Composable
fun RenderedMessage(
    item: RenderedMessageItem,
    onSaveAttachment: (String) -> Unit = {},
    attachmentTransfers: Map<String, CachedAttachment> = emptyMap(),
    attachmentActions: AttachmentActions = AttachmentActions(),
    modifier: Modifier = Modifier,
) {
    // Authored block order is preserved; only consecutive image attachments
    // merge into one gallery segment.
    val segments = remember(item.blocks) { MessageSegments.group(item.blocks) }
    Column(
        modifier = modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(
            text = stringResource(roleLabel(item.role)),
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.primary,
        )
        segments.forEach { segment ->
            when (segment) {
                is MessageSegment.Block -> BlockContent(
                    block = segment.block,
                    onSaveAttachment = onSaveAttachment,
                    attachmentTransfers = attachmentTransfers,
                    attachmentActions = attachmentActions,
                )
                is MessageSegment.ImageGallery -> AttachmentGalleryView(
                    images = segment.images,
                    transfers = attachmentTransfers,
                    actions = attachmentActions,
                )
            }
        }
    }
}

@Composable
fun RenderedPreview(item: RenderedPreviewItem, modifier: Modifier = Modifier) {
    Surface(
        modifier = modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
        color = MaterialTheme.colorScheme.surfaceVariant,
        shape = MaterialTheme.shapes.medium,
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (item.block.visible) {
                BlockContent(item.block, isStreaming = !item.incomplete)
            }
            if (item.incomplete) {
                Text(
                    text = stringResource(R.string.conversation_streaming_incomplete),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
fun BlockContent(
    block: RenderedBlock,
    onSaveAttachment: (String) -> Unit = {},
    modifier: Modifier = Modifier,
    isStreaming: Boolean = false,
    attachmentTransfers: Map<String, CachedAttachment> = emptyMap(),
    attachmentActions: AttachmentActions = AttachmentActions(),
) {
    when (block.kind) {
        MessageBlockKind.Code -> CodeBlock(block, modifier)
        MessageBlockKind.Notice -> NoticeBlock(
            notice = requireNotNull(block.notice),
            modifier = modifier,
        )

        MessageBlockKind.Attachment -> {
            val attachment = requireNotNull(block.attachment)
            if (attachment.isImage) {
                InlineAttachmentImage(
                    attachment = attachment,
                    transfer = attachmentTransfers[attachment.transferKey],
                    actions = attachmentActions,
                    modifier = modifier,
                )
            } else {
                AttachmentRow(
                    attachment = attachment,
                    onSave = { onSaveAttachment(attachment.attachmentId) },
                    modifier = modifier,
                )
            }
        }

        MessageBlockKind.Tool -> ToolResultBlock(
            block = block,
            onSaveAttachment = onSaveAttachment,
            attachmentTransfers = attachmentTransfers,
            attachmentActions = attachmentActions,
            modifier = modifier,
        )

        MessageBlockKind.Unknown -> UnknownBlock(block, modifier)
        MessageBlockKind.Text,
        MessageBlockKind.Reasoning,
        -> MarkdownBlock(block, modifier, isStreaming = isStreaming)
    }
}

@Composable
fun MarkdownBlock(
    block: RenderedBlock,
    modifier: Modifier = Modifier,
    isStreaming: Boolean = false,
) {
    Column(modifier = modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (block.markdown && !block.rawHtmlAsText) {
            // StreamMarkdown scrolls per block: only wide tables, code and math
            // scroll sideways, never the whole message content.
            StreamMarkdown(
                text = block.text,
                isStreaming = isStreaming,
                theme = StreamMarkdownTheme.fromMaterial3(MaterialTheme.colorScheme),
                config = rememberConversationMarkdownConfig(),
                modifier = Modifier.fillMaxWidth(),
            )
        } else {
            // Raw HTML and non-Markdown blocks stay literal selectable text.
            SelectionContainer {
                Text(text = block.text, style = MaterialTheme.typography.bodyLarge)
            }
        }
        if (block.links.isNotEmpty()) {
            SafeLinkRow(block)
        }
    }
}

/**
 * Host integration for the StreamMarkdown renderer: the Rust-backed parser, the
 * core highlighter as the unknown-language fallback, OS link opening and
 * clipboard copy. The renderer module itself has none of these dependencies.
 */
@Composable
private fun rememberConversationMarkdownConfig(): StreamMarkdownConfig {
    val uriHandler = LocalUriHandler.current
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    // All renderer chrome comes from the app's resources, so a zh-CN build shows
    // localized code/math/table controls instead of the module's English defaults.
    val copy = StreamMarkdownCopy(
        copy = stringResource(R.string.conversation_markdown_copy),
        copied = stringResource(R.string.conversation_markdown_copied),
        copyCode = stringResource(R.string.conversation_markdown_copy_code),
        collapse = stringResource(R.string.conversation_markdown_collapse),
        expand = stringResource(R.string.conversation_markdown_expand),
        wrapLines = stringResource(R.string.conversation_markdown_wrap_lines),
        unwrapLines = stringResource(R.string.conversation_markdown_unwrap_lines),
        fullScreen = stringResource(R.string.conversation_markdown_full_screen),
        close = stringResource(R.string.conversation_markdown_close),
        copyLatex = stringResource(R.string.conversation_markdown_copy_latex),
        showMoreLines = stringResource(R.string.conversation_markdown_show_more_lines),
        showFewerLines = stringResource(R.string.conversation_markdown_show_fewer_lines),
        showMoreRows = stringResource(R.string.conversation_markdown_show_more_rows),
        showFewerRows = stringResource(R.string.conversation_markdown_show_fewer_rows),
        codeBlock = stringResource(R.string.conversation_markdown_code_block),
        footnote = stringResource(R.string.conversation_markdown_footnote),
        table = stringResource(R.string.conversation_markdown_table),
        math = stringResource(R.string.conversation_markdown_math),
        streamingFormula = stringResource(R.string.conversation_markdown_streaming_formula),
        imageAltFallback = stringResource(R.string.conversation_markdown_image_alt_fallback),
        alertNote = stringResource(R.string.conversation_markdown_alert_note),
        alertTip = stringResource(R.string.conversation_markdown_alert_tip),
        alertImportant = stringResource(R.string.conversation_markdown_alert_important),
        alertWarning = stringResource(R.string.conversation_markdown_alert_warning),
        alertCaution = stringResource(R.string.conversation_markdown_alert_caution),
    )
    return remember(uriHandler, clipboard, scope, copy) {
        StreamMarkdownConfig(
            copy = copy,
            parser = RustMarkdownParser,
            mathRenderer = RustMathRenderer,
            fallbackHighlighter = RustMarkdownParser::highlight,
            onOpenLink = { url -> runCatching { uriHandler.openUri(url) } },
            onCopyCode = { code ->
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("whalerein.code", code)))
                }
            },
            onCopyLatex = { latex ->
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("whalerein.latex", latex)))
                }
            },
        )
    }
}

@Composable
private fun SafeLinkRow(block: RenderedBlock) {
    val uriHandler = LocalUriHandler.current
    Row(
        modifier = Modifier.horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        block.links.forEach { link ->
            AssistChip(
                onClick = { uriHandler.openUri(link.url) },
                label = {
                    Text(
                        text = stringResource(R.string.conversation_open_link, link.label),
                    )
                },
            )
        }
    }
}

@Composable
fun CodeBlock(block: RenderedBlock, modifier: Modifier = Modifier) {
    Card(
        modifier = modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(
            containerColor = MaterialTheme.colorScheme.surfaceVariant,
        ),
    ) {
        SelectionContainer {
            Text(
                text = block.text,
                fontFamily = FontFamily.Monospace,
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier
                    .horizontalScroll(rememberScrollState())
                    .padding(12.dp),
            )
        }
    }
}

@Composable
fun NoticeBlock(notice: RenderedNotice, modifier: Modifier = Modifier) {
    Card(
        modifier = modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(
            containerColor = MaterialTheme.colorScheme.tertiaryContainer,
        ),
    ) {
        Column(modifier = Modifier.padding(12.dp)) {
            Text(
                text = notice.title ?: stringResource(noticeLabel(notice.noticeKind)),
                style = MaterialTheme.typography.titleSmall,
            )
            Text(text = notice.body, style = MaterialTheme.typography.bodyMedium)
        }
    }
}

@Composable
fun AttachmentRow(
    attachment: RenderedAttachment,
    onSave: (String) -> Unit = {},
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(
            text = attachment.name ?: attachment.attachmentId,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.weight(1f),
        )
        Text(
            text = stringResource(
                if (attachment.available) {
                    R.string.conversation_attachment_available
                } else {
                    R.string.conversation_attachment_unavailable
                },
            ),
            style = MaterialTheme.typography.labelMedium,
        )
        if (attachment.available) {
            TextButton(onClick = { onSave(attachment.attachmentId) }) {
                Text(text = stringResource(R.string.conversation_attachment_save))
            }
        }
    }
}

@Composable
fun UnknownBlock(block: RenderedBlock, modifier: Modifier = Modifier) {
    if (block.text.isBlank()) {
        Text(
            text = stringResource(R.string.conversation_unsupported_block),
            style = MaterialTheme.typography.bodyMedium,
            modifier = modifier,
        )
    } else {
        SelectionContainer {
            Text(text = block.text, style = MaterialTheme.typography.bodyMedium, modifier = modifier)
        }
    }
}

@Composable
fun ToolCard(
    item: RenderedToolItem,
    expanded: Boolean,
    onToggle: () -> Unit,
    modifier: Modifier = Modifier,
    onSaveAttachment: (String) -> Unit = {},
    attachmentTransfers: Map<String, CachedAttachment> = emptyMap(),
    attachmentActions: AttachmentActions = AttachmentActions(),
) {
    Card(modifier = modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp)) {
        Column(
            modifier = Modifier.padding(12.dp).widthIn(min = 0.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                text = item.name,
                style = MaterialTheme.typography.titleSmall,
            )
            SelectionContainer {
                Text(
                    text = item.displayText,
                    style = MaterialTheme.typography.bodySmall,
                    fontFamily = FontFamily.Monospace,
                )
            }
            if (expanded && item.attachments.isNotEmpty()) {
                Text(
                    text = stringResource(R.string.conversation_tool_attachments),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                ToolAttachmentStrip(
                    attachments = item.attachments,
                    transfers = attachmentTransfers,
                    actions = attachmentActions,
                    onSaveAttachment = onSaveAttachment,
                )
            }
            if (item.expandable) {
                TextButton(onClick = onToggle) {
                    Text(
                        text = stringResource(
                            if (expanded) {
                                R.string.conversation_tool_collapse
                            } else {
                                R.string.conversation_tool_expand
                            },
                        ),
                    )
                }
            }
        }
    }
}

/** Committed tool result: summary text plus any attachment parts it returned. */
@Composable
private fun ToolResultBlock(
    block: RenderedBlock,
    onSaveAttachment: (String) -> Unit,
    attachmentTransfers: Map<String, CachedAttachment>,
    attachmentActions: AttachmentActions,
    modifier: Modifier = Modifier,
) {
    Column(
        modifier = modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        if (block.text.isNotBlank()) {
            SelectionContainer {
                Text(text = block.text, style = MaterialTheme.typography.bodyMedium)
            }
        }
        if (block.toolAttachments.isNotEmpty()) {
            ToolAttachmentStrip(
                attachments = block.toolAttachments,
                transfers = attachmentTransfers,
                actions = attachmentActions,
                onSaveAttachment = onSaveAttachment,
            )
        }
    }
}

private fun roleLabel(role: com.whalerein.android.state.conversation.MessageRole): Int = when (role) {
    com.whalerein.android.state.conversation.MessageRole.User -> R.string.conversation_role_user
    com.whalerein.android.state.conversation.MessageRole.Assistant -> R.string.conversation_role_assistant
    com.whalerein.android.state.conversation.MessageRole.Tool -> R.string.conversation_role_tool
    com.whalerein.android.state.conversation.MessageRole.System -> R.string.conversation_role_system
}

private fun noticeLabel(kind: String): Int = when (kind) {
    "warning" -> R.string.conversation_notice_warning
    "error" -> R.string.conversation_notice_error
    "info" -> R.string.conversation_notice_info
    else -> R.string.conversation_notice_default
}
