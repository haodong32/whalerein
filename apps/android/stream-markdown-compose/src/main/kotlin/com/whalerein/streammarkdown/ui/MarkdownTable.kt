package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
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
    val folded = FoldPolicy.shouldFoldTable(rows.size, config.foldTableRowThreshold) && !expanded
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
            .testTag("stream-markdown.table")
            .border(1.dp, theme.tableBorder, androidx.compose.material3.MaterialTheme.shapes.small),
        color = theme.colorScheme.surface,
        shape = androidx.compose.material3.MaterialTheme.shapes.small,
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
            if (FoldPolicy.shouldFoldTable(rows.size, config.foldTableRowThreshold)) {
                TextButton(onClick = { expanded = !expanded }) {
                    Text(
                        text = if (folded) {
                            String.format(Locale.ROOT, copy.showMoreRows, rows.size)
                        } else {
                            copy.showFewerRows
                        },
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
            rows.forEach { row ->
                for (column in 0 until columnCount) {
                    TableCell(
                        spans = row.getOrNull(column).orEmpty(),
                        style = theme.bodyTextStyle,
                        textAlign = textAlignFor(alignments.getOrNull(column)),
                        background = theme.colorScheme.surface,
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
    Box(
        modifier = Modifier
            .background(background)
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
