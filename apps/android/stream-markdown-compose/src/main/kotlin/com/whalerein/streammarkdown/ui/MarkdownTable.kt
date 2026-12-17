package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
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
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.dp
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.model.MarkdownTableAlignment
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownConfig
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownCopy
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme
import java.util.Locale

/**
 * A GFM table.
 *
 * Only the table itself scrolls horizontally, so a wide table never drags the
 * surrounding message sideways. Columns are measured to their widest cell and
 * laid out with a custom `Layout`, which makes the per-column alignment from the
 * IR visible even though Compose has no table primitive. Tables with more than
 * [com.whalerein.streammarkdown.theme.StreamMarkdownConfig.foldTableRowThreshold]
 * body rows fold by default.
 */
@Composable
fun MarkdownTable(
    alignments: List<MarkdownTableAlignment>,
    headers: List<List<MarkdownInlineSpan>>,
    rows: List<List<List<MarkdownInlineSpan>>>,
    modifier: Modifier = Modifier,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val config = LocalStreamMarkdownConfig.current
    val copy = LocalStreamMarkdownCopy.current
    var expanded by remember { mutableStateOf(false) }
    val canFold = FoldPolicy.shouldFoldTable(rows.size, config.foldTableRowThreshold)
    val folded = canFold && !expanded
    val visibleRows = if (folded) {
        rows.take(FoldPolicy.collapsedTableRowCount(config.foldTableRowThreshold))
    } else {
        rows
    }
    val columnCount = maxOf(
        headers.size,
        rows.maxOfOrNull { it.size } ?: 0,
        alignments.size,
        1,
    )
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("stream-markdown.table"),
        color = theme.colorScheme.surface,
        shape = RoundedCornerShape(16.dp),
        border = BorderStroke(0.5.dp, theme.tableBorder),
    ) {
        Column {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
            ) {
                MarkdownTableGrid(
                    alignments = alignments,
                    headers = headers,
                    rows = visibleRows,
                    columnCount = columnCount,
                )
            }
            if (canFold) {
                HorizontalDivider(thickness = 0.5.dp, color = theme.tableBorder)
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(theme.tableHeaderBackground)
                        .clickable { expanded = !expanded }
                        .padding(vertical = 10.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = if (folded) {
                            String.format(Locale.ROOT, copy.showMoreRows, rows.size)
                        } else {
                            copy.showFewerRows
                        },
                        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = theme.colorScheme.primary,
                    )
                }
            }
        }
    }
}

@Composable
private fun MarkdownTableGrid(
    alignments: List<MarkdownTableAlignment>,
    headers: List<List<MarkdownInlineSpan>>,
    rows: List<List<List<MarkdownInlineSpan>>>,
    columnCount: Int,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val headerStyle = theme.bodyTextStyle.copy(fontWeight = FontWeight.Bold)
    Layout(
        content = {
            for (column in 0 until columnCount) {
                val spans = headers.getOrNull(column).orEmpty()
                TableCell(
                    spans = spans,
                    style = headerStyle,
                    textAlign = textAlignFor(alignments.getOrNull(column)),
                    background = theme.tableHeaderBackground,
                )
            }
            rows.forEachIndexed { rowIndex, row ->
                val fill = if (rowIndex % 2 == 1) {
                    theme.tableHeaderBackground.copy(alpha = 0.45f)
                } else {
                    theme.colorScheme.surface
                }
                for (column in 0 until columnCount) {
                    TableCell(
                        spans = row.getOrNull(column).orEmpty(),
                        style = theme.bodyTextStyle,
                        textAlign = textAlignFor(alignments.getOrNull(column)),
                        background = fill,
                    )
                }
            }
        },
    ) { measurables, constraints ->
        val intrinsicWidths = IntArray(columnCount)
        measurables.forEachIndexed { index, measurable ->
            val column = index % columnCount
            val width = measurable.maxIntrinsicWidth(constraints.maxHeight)
            if (width > intrinsicWidths[column]) intrinsicWidths[column] = width
        }
        val columnWidths = IntArray(columnCount) { index ->
            intrinsicWidths[index].coerceIn(MIN_COLUMN_WIDTH_PX, MAX_COLUMN_WIDTH_PX)
        }
        val placeables = measurables.mapIndexed { index, measurable ->
            val width = columnWidths[index % columnCount]
            measurable.measure(
                Constraints(
                    minWidth = width,
                    maxWidth = width,
                    minHeight = 0,
                    maxHeight = constraints.maxHeight,
                ),
            )
        }
        val rowCount = if (measurables.isEmpty()) 0 else measurables.size / columnCount
        val rowHeights = IntArray(rowCount) { row ->
            (0 until columnCount).maxOf { column ->
                placeables[row * columnCount + column].height
            }
        }
        val totalWidth = columnWidths.sum()
        val totalHeight = rowHeights.sum()
        layout(totalWidth, totalHeight) {
            var y = 0
            for (row in 0 until rowCount) {
                var x = 0
                for (column in 0 until columnCount) {
                    placeables[row * columnCount + column].placeRelative(x, y)
                    x += columnWidths[column]
                }
                y += rowHeights[row]
            }
        }
    }
}

@Composable
private fun TableCell(
    spans: List<MarkdownInlineSpan>,
    style: TextStyle,
    textAlign: TextAlign,
    background: androidx.compose.ui.graphics.Color,
) {
    val borderColor = checkNotNull(LocalStreamMarkdownTheme.current).tableBorder
    Box(
        modifier = Modifier
            .background(background)
            .drawBehind {
                val stroke = 0.5.dp.toPx()
                drawLine(
                    color = borderColor,
                    start = Offset(0f, size.height - stroke / 2f),
                    end = Offset(size.width, size.height - stroke / 2f),
                    strokeWidth = stroke,
                )
                drawLine(
                    color = borderColor,
                    start = Offset(size.width - stroke / 2f, 0f),
                    end = Offset(size.width - stroke / 2f, size.height),
                    strokeWidth = stroke,
                )
            }
            .padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        InlineText(
            spans = spans,
            style = style,
            textAlign = textAlign,
            modifier = Modifier.fillMaxWidth(),
        )
    }
}

private fun textAlignFor(alignment: MarkdownTableAlignment?): TextAlign = when (alignment) {
    MarkdownTableAlignment.Left -> TextAlign.Start
    MarkdownTableAlignment.Center -> TextAlign.Center
    MarkdownTableAlignment.Right -> TextAlign.End
    MarkdownTableAlignment.None, null -> TextAlign.Start
}

private const val MIN_COLUMN_WIDTH_PX = 24
private const val MAX_COLUMN_WIDTH_PX = 4096
