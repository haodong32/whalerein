package com.whalerein.streammarkdown.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.whalerein.streammarkdown.model.MarkdownAlertKind
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownCopy
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme
import java.util.Locale

/** A paragraph of inline content. */
@Composable
internal fun ParagraphBlock(kind: MarkdownBlockKind.Paragraph) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    SelectableInlineText(spans = kind.inlines, style = theme.bodyTextStyle)
}

/** A heading level 1..6 with the theme's heading type scale. */
@Composable
internal fun HeadingBlock(kind: MarkdownBlockKind.Heading) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val level = kind.level.coerceIn(1, 6)
    Box(modifier = Modifier.semantics { heading() }) {
        SelectableInlineText(spans = kind.inlines, style = theme.headingStyle(level))
    }
}

/** A (possibly nested) ordered, unordered or task list. */
@Composable
internal fun ListBlockView(node: ResolvedBlockNode, kind: MarkdownBlockKind.ListBlock) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        node.listItems.forEachIndexed { index, item ->
            Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.Top) {
                Box(
                    modifier = Modifier.width(MARKER_WIDTH).padding(end = 8.dp),
                    contentAlignment = Alignment.TopEnd,
                ) {
                    when (val checked = item.item.checked) {
                        null -> Text(
                            text = if (kind.ordered) {
                                "${kind.startIndex + index}."
                            } else {
                                "\u2022"
                            },
                            style = theme.bodyTextStyle,
                            color = theme.colorScheme.onSurfaceVariant,
                        )

                        else -> Checkbox(
                            checked = checked,
                            onCheckedChange = null,
                            modifier = Modifier.padding(top = 2.dp),
                        )
                    }
                }
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    item.children.forEach { child -> RenderBlockNode(child) }
                }
            }
        }
    }
}

/** A block quote, optionally one of the five GitHub alert variants. */
@Composable
internal fun QuoteBlock(node: ResolvedBlockNode, kind: MarkdownBlockKind.Quote) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val copy = LocalStreamMarkdownCopy.current
    val alert = kind.alert
    val barColor = alert?.let { theme.alertColor(it) } ?: theme.quoteBar
    val background = alert?.let { theme.alertColor(it).copy(alpha = 0.08f) }
        ?: theme.codeBackground
    val shape = RoundedCornerShape(12.dp)
    // Draw the left accent bar in `drawBehind` rather than `IntrinsicSize.Min`
    // so 16-level nested quotes stay O(N) instead of O(2^depth) intrinsic passes.
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(background, shape)
            .drawBehind {
                drawRect(
                    color = barColor,
                    size = Size(width = 4.dp.toPx(), height = size.height),
                )
            }
            .padding(start = 16.dp, end = 14.dp, top = 10.dp, bottom = 10.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (alert != null) {
            Surface(
                color = theme.alertColor(alert).copy(alpha = 0.16f),
                shape = CircleShape,
            ) {
                Text(
                    text = alertLabel(alert, copy).uppercase(Locale.ROOT),
                    style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                    color = theme.alertColor(alert),
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 3.dp),
                )
            }
        }
        node.children.forEach { child -> RenderBlockNode(child) }
    }
}

/** `<details>` block: Material 3 Expressive tonal disclosure card. */
@Composable
internal fun DetailsBlock(node: ResolvedBlockNode, kind: MarkdownBlockKind.Details) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val copy = LocalStreamMarkdownCopy.current
    var expanded by remember { mutableStateOf(false) }
    val shape = RoundedCornerShape(12.dp)
    Surface(
        modifier = Modifier.fillMaxWidth(),
        color = theme.codeBackground,
        shape = shape,
        border = BorderStroke(0.5.dp, theme.tableBorder),
    ) {
        Column {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable(
                        onClickLabel = if (expanded) copy.collapse else copy.expand,
                    ) { expanded = !expanded }
                    .padding(horizontal = 14.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Surface(
                    color = theme.colorScheme.secondaryContainer,
                    shape = CircleShape,
                ) {
                    Text(
                        text = if (expanded) "\u25BE" else "\u25B8",
                        style = MaterialTheme.typography.labelMedium,
                        color = theme.colorScheme.onSecondaryContainer,
                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                    )
                }
                SelectableInlineText(spans = kind.summary, style = theme.bodyTextStyle)
            }
            AnimatedVisibility(visible = expanded) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 14.dp, end = 14.dp, bottom = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    HorizontalDivider(color = theme.colorScheme.outlineVariant.copy(alpha = 0.5f))
                    node.children.forEach { child -> RenderBlockNode(child) }
                }
            }
        }
    }
}

/** A footnote definition rendered at its reference position. */
@Composable
internal fun FootnoteBlock(node: ResolvedBlockNode, kind: MarkdownBlockKind.FootnoteDefinition) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val copy = LocalStreamMarkdownCopy.current
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(
            text = String.format(Locale.ROOT, copy.footnote, kind.label),
            style = theme.bodyTextStyle,
            color = theme.colorScheme.onSurfaceVariant,
        )
        Column(
            modifier = Modifier.padding(start = 12.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            node.children.forEach { child -> RenderBlockNode(child) }
        }
    }
}

/** A thematic break. */
@Composable
internal fun RuleBlock() {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    HorizontalDivider(color = theme.colorScheme.outlineVariant)
}

private fun alertLabel(
    alert: MarkdownAlertKind,
    copy: com.whalerein.streammarkdown.theme.StreamMarkdownCopy,
): String = when (alert) {
    MarkdownAlertKind.Note -> copy.alertNote
    MarkdownAlertKind.Tip -> copy.alertTip
    MarkdownAlertKind.Important -> copy.alertImportant
    MarkdownAlertKind.Warning -> copy.alertWarning
    MarkdownAlertKind.Caution -> copy.alertCaution
}

private val MARKER_WIDTH = 24.dp
