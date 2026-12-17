package com.whalerein.streammarkdown.ui

import com.whalerein.streammarkdown.math.MathFallbackPolicy
import com.whalerein.streammarkdown.math.MathRenderResult
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/** Fold thresholds, streaming coalescing and math degrade rules. */
class RenderPolicyTest {

    @Test
    fun `code line count ignores a trailing newline`() {
        assertEquals(0, FoldPolicy.codeLineCount(""))
        assertEquals(1, FoldPolicy.codeLineCount("a"))
        assertEquals(1, FoldPolicy.codeLineCount("a\n"))
        assertEquals(2, FoldPolicy.codeLineCount("a\nb"))
        assertEquals(2, FoldPolicy.codeLineCount("a\nb\n"))
        assertEquals(3, FoldPolicy.codeLineCount("a\nb\nc\n"))
    }

    @Test
    fun `code blocks fold only above the threshold`() {
        assertFalse(FoldPolicy.shouldFoldCode(24, 25))
        assertFalse(FoldPolicy.shouldFoldCode(25, 25))
        assertTrue(FoldPolicy.shouldFoldCode(26, 25))
        assertFalse(FoldPolicy.shouldFoldCode(1000, 0))
        assertFalse(FoldPolicy.shouldFoldCode(1000, -1))
    }

    @Test
    fun `visible code lines respect fold and expansion`() {
        assertEquals(0 until 25, FoldPolicy.visibleCodeLines(lineCount = 30, expanded = false))
        assertEquals(0 until 30, FoldPolicy.visibleCodeLines(lineCount = 30, expanded = true))
        assertEquals(0 until 10, FoldPolicy.visibleCodeLines(lineCount = 10, expanded = false))
        assertEquals(IntRange.EMPTY, FoldPolicy.visibleCodeLines(lineCount = 0, expanded = false))
        assertEquals(0 until 5, FoldPolicy.visibleCodeLines(lineCount = 8, expanded = false, threshold = 5))
    }

    @Test
    fun `tables fold only above 30 rows`() {
        assertFalse(FoldPolicy.shouldFoldTable(30, 30))
        assertTrue(FoldPolicy.shouldFoldTable(31, 30))
        assertFalse(FoldPolicy.shouldFoldTable(100, 0))
        assertEquals(0 until 30, FoldPolicy.visibleTableRows(rowCount = 31, expanded = false))
        assertEquals(0 until 31, FoldPolicy.visibleTableRows(rowCount = 31, expanded = true))
    }

    @Test
    fun `streaming coalescer renders the first frame immediately then at 30 Hz`() {
        val coalescer = StreamingCoalescer(frameIntervalNanos = 33_000_000L)
        assertEquals(0L, coalescer.delayUntilNextFrameNanos(1_000L))
        coalescer.markFrameRendered(1_000L)
        assertEquals(0L, coalescer.delayUntilNextFrameNanos(1_000L + 33_000_000L))
        assertEquals(23_000_000L, coalescer.delayUntilNextFrameNanos(1_000L + 10_000_000L))
        assertFalse(coalescer.canRenderNow(1_000L + 10_000_000L))
        assertTrue(coalescer.canRenderNow(1_000L + 40_000_000L))
        coalescer.reset()
        assertEquals(0L, coalescer.delayUntilNextFrameNanos(1_000L))
    }

    @Test
    fun `default coalescer interval is roughly 30 Hz`() {
        assertEquals(33L, StreamingCoalescer.DEFAULT_FRAME_INTERVAL_MILLIS)
        assertEquals(33_000_000L, StreamingCoalescer.DEFAULT_STREAMING_FRAME_INTERVAL_NANOS)
    }

    @Test
    fun `math degrades to text for streaming invalid or missing renderers`() {
        assertTrue(MathFallbackPolicy.shouldRenderText("x^2", isClosed = false, rendererAvailable = true))
        assertTrue(MathFallbackPolicy.shouldRenderText("x^2", isClosed = true, rendererAvailable = false))
        assertTrue(MathFallbackPolicy.shouldRenderText("", isClosed = true, rendererAvailable = true))
        assertTrue(
            MathFallbackPolicy.shouldRenderText(
                "x^2",
                isClosed = true,
                rendererAvailable = true,
                renderFailed = true,
            ),
        )
        assertFalse(MathFallbackPolicy.shouldRenderText("x^2", isClosed = true, rendererAvailable = true))
    }

    @Test
    fun `unusable math results are rejected`() {
        assertFalse(MathFallbackPolicy.isUsable(null))
        assertFalse(MathFallbackPolicy.isUsable(MathRenderResult.Unsupported("unsupported command")))
    }
}
