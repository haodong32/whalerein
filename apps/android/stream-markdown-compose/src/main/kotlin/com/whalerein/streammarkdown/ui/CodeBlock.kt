package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.delay
import com.whalerein.streammarkdown.highlight.DiffLineTints
import com.whalerein.streammarkdown.highlight.HighlightSpanMapper
import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownConfig
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownCopy
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme
import java.util.Locale

/** One rendered code line: its number, highlighted slice and diff tint. */
internal data class CodeLine(
    val number: Int,
    val text: AnnotatedString,
    val tint: MarkdownHighlightKind?,
)

/**
 * A fenced code block.
 *
 * - line numbers are rendered in their own column and use the same monospace
 *   metrics as the code, so numbers never drift from wrapped lines;
 * - horizontal scrolling and soft wrapping are a per-block toggle (the default
 *   is horizontal scrolling, which keeps indentation intact) and only the block
 *   itself scrolls, never the message;
 * - more than [com.whalerein.streammarkdown.theme.StreamMarkdownConfig.foldCodeLineThreshold]
 *   lines fold with an expand/collapse control;
 * - `diff` blocks paint per-line add/delete/hunk tints;
 * - a full-screen dialog offers free text selection and copy;
 * - [com.whalerein.streammarkdown.theme.StreamMarkdownConfig.customCodeBlock] can
 *   take over a language before the built-in block runs.
 */
@Composable
fun CodeBlock(
    language: String?,
    content: String,
    spans: List<MarkdownHighlightSpan>,
    isClosed: Boolean,
    modifier: Modifier = Modifier,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val config = LocalStreamMarkdownConfig.current
    val copy = LocalStreamMarkdownCopy.current

    if (config.customCodeBlock?.invoke(language, content) == true) return

    val fallbackSpans = remember(content, language, config.fallbackHighlighter) {
        if (spans.isEmpty()) config.fallbackHighlighter?.invoke(content, language) ?: emptyList() else spans
    }
    val highlighted = remember(content, fallbackSpans, theme) {
        HighlightSpanMapper.toAnnotatedString(
            code = content,
            spans = fallbackSpans,
            syntax = theme.syntax,
            baseStyle = SpanStyle(color = theme.colorScheme.onSurface),
        )
    }
    val tintKinds = remember(content, fallbackSpans) {
        DiffLineTints.lineKinds(content, fallbackSpans)
    }
    val lines = remember(content, highlighted, tintKinds, isClosed) {
        buildCodeLines(content, highlighted, tintKinds, isClosed)
    }
    val lineCount = lines.size
    var expanded by remember { mutableStateOf(false) }
    var wrapped by remember { mutableStateOf(false) }
    var fullScreen by remember { mutableStateOf(false) }
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(1_800L)
            copied = false
        }
    }
    val isDiff = remember(tintKinds) { tintKinds.any { it != null } }
    val canFold = FoldPolicy.shouldFoldCode(lineCount, config.foldCodeLineThreshold)
    val folded = canFold && !expanded
    val visibleCount = if (folded) {
        FoldPolicy.collapsedCodeLineCount(config.foldCodeLineThreshold)
    } else {
        lineCount
    }
    val visibleLines = lines.take(visibleCount)
    val numberWidth = remember(lineCount, theme) { lineNumberWidth(lineCount, theme.codeTextStyle.fontSize.value) }

    Surface(
        modifier = modifier.fillMaxWidth(),
        color = theme.codeBackground,
        shape = RoundedCornerShape(16.dp),
        border = BorderStroke(0.5.dp, theme.tableBorder),
    ) {
        Column(modifier = Modifier.fillMaxWidth()) {
            CodeBlockHeader(
                language = language,
                wrapped = wrapped,
                showCopy = config.onCopyCode != null,
                copied = copied,
                onToggleWrap = { wrapped = !wrapped },
                onCopy = {
                    config.onCopyCode?.invoke(content)
                    copied = true
                },
                onFullScreen = { fullScreen = true },
            )
            HorizontalDivider(thickness = 0.5.dp, color = theme.tableBorder)
            if (!wrapped && !isDiff) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState())
                        .padding(vertical = 8.dp),
                ) {
                    if (config.showLineNumbers) {
                        LineNumberColumn(visibleLines, numberWidth, theme)
                    }
                    Column {
                        visibleLines.forEach { line ->
                            CodeLineRow(line, theme)
                        }
                    }
                }
            } else {
                Column(modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                    visibleLines.forEach { line ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(backgroundTintFor(line.tint, theme))
                                .padding(horizontal = 12.dp, vertical = 1.dp),
                        ) {
                            if (config.showLineNumbers) {
                                Text(
                                    text = line.number.toString(),
                                    style = theme.codeTextStyle,
                                    color = theme.colorScheme.onSurfaceVariant,
                                    textAlign = TextAlign.End,
                                    modifier = Modifier.width(numberWidth).padding(end = 8.dp),
                                )
                            }
                            Text(
                                text = line.text,
                                style = theme.codeTextStyle,
                                modifier = Modifier.weight(1f),
                            )
                        }
                    }
                }
            }
            if (canFold) {
                HorizontalDivider(color = theme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(theme.codeHeaderBackground)
                        .clickable { expanded = !expanded }
                        .padding(vertical = 10.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = if (folded) {
                            String.format(Locale.ROOT, copy.showMoreLines, lineCount)
                        } else {
                            copy.showFewerLines
                        },
                        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = theme.colorScheme.primary,
                    )
                }
            }
        }
    }

    if (fullScreen) {
        CodeBlockFullScreen(
            language = language,
            annotated = highlighted,
            onDismiss = { fullScreen = false },
            onCopy = {
                config.onCopyCode?.invoke(content)
                copied = true
            },
        )
    }
}

@Composable
private fun CodeBlockHeader(
    language: String?,
    wrapped: Boolean,
    showCopy: Boolean,
    copied: Boolean,
    onToggleWrap: () -> Unit,
    onCopy: () -> Unit,
    onFullScreen: () -> Unit,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val copy = LocalStreamMarkdownCopy.current
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(theme.codeHeaderBackground)
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text(
            text = (language?.takeIf { it.isNotBlank() } ?: copy.codeBlock).lowercase(Locale.ROOT),
            style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
            color = theme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f),
        )
        ExpressiveActionPill(
            label = if (wrapped) copy.unwrapLines else copy.wrapLines,
            active = wrapped,
            onClick = onToggleWrap,
        )
        if (showCopy) {
            ExpressiveActionPill(
                label = if (copied) copy.copied else copy.copyCode,
                active = copied,
                onClick = onCopy,
            )
        }
        ExpressiveActionPill(
            label = copy.fullScreen,
            active = false,
            onClick = onFullScreen,
        )
    }
}

@Composable
private fun ExpressiveActionPill(
    label: String,
    active: Boolean,
    onClick: () -> Unit,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val containerColor = if (active) {
        theme.colorScheme.primary.copy(alpha = 0.12f)
    } else {
        androidx.compose.ui.graphics.Color.Transparent
    }
    val contentColor = if (active) {
        theme.colorScheme.primary
    } else {
        theme.colorScheme.onSurfaceVariant
    }
    Surface(
        color = containerColor,
        shape = CircleShape,
        modifier = Modifier
            .clip(CircleShape)
            .clickable(onClick = onClick),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Medium),
            color = contentColor,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
        )
    }
}

@Composable
private fun LineNumberColumn(
    lines: List<CodeLine>,
    numberWidth: Dp,
    theme: com.whalerein.streammarkdown.theme.StreamMarkdownTheme,
) {
    Column(modifier = Modifier.padding(start = 12.dp)) {
        lines.forEach { line ->
            Text(
                text = line.number.toString(),
                style = theme.codeTextStyle,
                color = theme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.End,
                modifier = Modifier.width(numberWidth),
            )
        }
    }
}

@Composable
private fun CodeLineRow(
    line: CodeLine,
    theme: com.whalerein.streammarkdown.theme.StreamMarkdownTheme,
) {
    Text(
        text = line.text,
        style = theme.codeTextStyle,
        modifier = Modifier.padding(horizontal = 8.dp),
    )
}

@Composable
private fun CodeBlockFullScreen(
    language: String?,
    annotated: AnnotatedString,
    onDismiss: () -> Unit,
    onCopy: () -> Unit,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val copy = LocalStreamMarkdownCopy.current
    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Surface(modifier = Modifier.fillMaxSize(), color = theme.codeBackground) {
            Column(modifier = Modifier.fillMaxSize().padding(12.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        text = language?.takeIf { it.isNotBlank() } ?: copy.codeBlock,
                        style = theme.codeTextStyle,
                        color = theme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(onClick = onCopy) { Text(copy.copyCode) }
                    TextButton(onClick = onDismiss) { Text(copy.close) }
                }
                HorizontalDivider(color = theme.colorScheme.outlineVariant)
                SelectionContainer(
                    modifier = Modifier.fillMaxWidth().weight(1f),
                ) {
                    Text(
                        text = annotated,
                        style = theme.codeTextStyle,
                        modifier = Modifier
                            .fillMaxSize()
                            .verticalScroll(rememberScrollState())
                            .horizontalScroll(rememberScrollState())
                            .padding(vertical = 8.dp),
                    )
                }
            }
        }
    }
}

private fun backgroundTintFor(
    tint: MarkdownHighlightKind?,
    theme: com.whalerein.streammarkdown.theme.StreamMarkdownTheme,
): androidx.compose.ui.graphics.Color = DiffLineTints.tintColor(
    kind = tint,
    add = theme.diffAddBackground,
    delete = theme.diffDeleteBackground,
    hunk = theme.diffHunkBackground,
) ?: androidx.compose.ui.graphics.Color.Transparent

/** Width reserved for the line-number gutter; monospace digits are uniform. */
private fun lineNumberWidth(lineCount: Int, fontSizeSp: Float): Dp {
    val digits = lineCount.coerceAtLeast(1).toString().length
    val emWidth = if (fontSizeSp > 0f) fontSizeSp else 14f
    return (digits * emWidth * 0.62f + 2f).dp
}

/**
 * Splits highlighted code into display lines.
 *
 * A trailing newline does not create an extra empty line (matching
 * [FoldPolicy.codeLineCount]); the final line of an open streaming block gets a
 * caret so the user sees that more content is coming.
 */
internal fun buildCodeLines(
    content: String,
    annotated: AnnotatedString,
    tintKinds: List<MarkdownHighlightKind?>,
    isClosed: Boolean,
): List<CodeLine> {
    val lineCount = FoldPolicy.codeLineCount(content)
    if (lineCount == 0) return emptyList()
    val starts = DiffLineTints.lineStartCharOffsets(content)
    val lastContentIndex = if (content.endsWith('\n')) content.length - 1 else content.length
    return (0 until lineCount).map { index ->
        val start = starts[index].coerceIn(0, content.length)
        val rawEnd = if (index + 1 < starts.size) starts[index + 1] - 1 else lastContentIndex
        val end = rawEnd.coerceIn(start, content.length)
        var slice = if (start < end) annotated.subSequence(start, end) else AnnotatedString("")
        if (!isClosed && index == lineCount - 1) {
            slice = buildAnnotatedString {
                append(slice)
                append("\u258C")
            }
        }
        CodeLine(
            number = index + 1,
            text = slice,
            tint = tintKinds.getOrNull(index),
        )
    }
}
