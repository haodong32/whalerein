package com.whalerein.streammarkdown.ui

import com.whalerein.streammarkdown.theme.StreamMarkdownConfig

/**
 * Fold thresholds for code blocks and tables.
 *
 * The product contract is "more than 25 code lines" and "more than 30 table
 * rows" fold by default, with the threshold configurable per host and a
 * non-positive threshold disabling folding. Kept pure so the exact boundary
 * semantics are unit tested without an instrumented device.
 */
object FoldPolicy {
    const val DEFAULT_CODE_LINE_THRESHOLD: Int = StreamMarkdownConfig.DEFAULT_CODE_FOLD_LINES
    const val DEFAULT_TABLE_ROW_THRESHOLD: Int = StreamMarkdownConfig.DEFAULT_TABLE_FOLD_ROWS

    /**
     * Number of displayed lines in [content]. A trailing newline (common for
     * fenced code content from CommonMark) does not count as an extra empty line.
     */
    fun codeLineCount(content: String): Int {
        if (content.isEmpty()) return 0
        var newlines = 0
        for (char in content) {
            if (char == '\n') newlines++
        }
        return if (content.endsWith('\n')) newlines else newlines + 1
    }

    /** True when a code block with [lineCount] lines folds for [threshold]. */
    fun shouldFoldCode(lineCount: Int, threshold: Int = DEFAULT_CODE_LINE_THRESHOLD): Boolean =
        threshold > 0 && lineCount > threshold

    /** True when a table with [rowCount] body rows folds for [threshold]. */
    fun shouldFoldTable(rowCount: Int, threshold: Int = DEFAULT_TABLE_ROW_THRESHOLD): Boolean =
        threshold > 0 && rowCount > threshold

    /** Number of code lines initially visible when folded (threshold when positive). */
    fun collapsedCodeLineCount(threshold: Int = DEFAULT_CODE_LINE_THRESHOLD): Int =
        threshold.coerceAtLeast(0)

    /** Number of table body rows initially visible when folded. */
    fun collapsedTableRowCount(threshold: Int = DEFAULT_TABLE_ROW_THRESHOLD): Int =
        threshold.coerceAtLeast(0)

    /** Index range of visible lines. */
    fun visibleCodeLines(
        lineCount: Int,
        expanded: Boolean,
        threshold: Int = DEFAULT_CODE_LINE_THRESHOLD,
    ): IntRange {
        if (lineCount <= 0) return IntRange.EMPTY
        val limit = if (expanded || !shouldFoldCode(lineCount, threshold)) {
            lineCount
        } else {
            collapsedCodeLineCount(threshold)
        }
        return 0 until limit
    }

    /** Index range of visible table body rows. */
    fun visibleTableRows(
        rowCount: Int,
        expanded: Boolean,
        threshold: Int = DEFAULT_TABLE_ROW_THRESHOLD,
    ): IntRange {
        if (rowCount <= 0) return IntRange.EMPTY
        val limit = if (expanded || !shouldFoldTable(rowCount, threshold)) {
            rowCount
        } else {
            collapsedTableRowCount(threshold)
        }
        return 0 until limit
    }
}

/**
 * Coalescing policy used while streaming.
 *
 * The `text` entry point reparses and redraws at most once per
 * [frameIntervalNanos] (33 ms by default, roughly 30 Hz) while `isStreaming`, and
 * skips this gate entirely for the final frame. The clock is injected so the
 * policy is unit tested without sleeping.
 */
class StreamingCoalescer(
    private val frameIntervalNanos: Long = DEFAULT_STREAMING_FRAME_INTERVAL_NANOS,
) {
    private var lastFrameNanos: Long = NOT_SET

    /** Nanoseconds to wait before the next allowed frame; zero means "render now". */
    fun delayUntilNextFrameNanos(nowNanos: Long): Long {
        if (lastFrameNanos == NOT_SET) return 0L
        val elapsed = nowNanos - lastFrameNanos
        return if (elapsed >= frameIntervalNanos) 0L else frameIntervalNanos - elapsed
    }

    /** Records that a frame was rendered at [nowNanos]. */
    fun markFrameRendered(nowNanos: Long) {
        lastFrameNanos = nowNanos
    }

    /** Clears the gate, for example when streaming (re)starts. */
    fun reset() {
        lastFrameNanos = NOT_SET
    }

    /** True when a frame may be rendered now. */
    fun canRenderNow(nowNanos: Long): Boolean = delayUntilNextFrameNanos(nowNanos) == 0L

    companion object {
        const val DEFAULT_FRAME_INTERVAL_MILLIS: Long = 33L
        const val DEFAULT_STREAMING_FRAME_INTERVAL_NANOS: Long = DEFAULT_FRAME_INTERVAL_MILLIS * 1_000_000L
        private const val NOT_SET = Long.MIN_VALUE
    }
}
