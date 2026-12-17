package com.whalerein.streammarkdown

import androidx.compose.material3.lightColorScheme
import com.whalerein.streammarkdown.highlight.HighlightSpanMapper
import com.whalerein.streammarkdown.model.MarkdownBlock
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.model.MarkdownInlineKind
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme
import com.whalerein.streammarkdown.ui.ArenaResolver
import com.whalerein.streammarkdown.ui.InlineTextModelBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/**
 * Machine-independent JVM performance layer (plan section 8.2, layer 3 — JVM part).
 *
 * These are regression guards, not machine benchmarks: they warm up, take the *best*
 * of several runs (so a loaded CI host cannot fail them), assert only generous
 * relative/absolute bounds, and print one measurement line per check so an
 * acceptance run can quote real numbers. Device-side frame timing (layer 2/3
 * macrobenchmarks) is deliberately out of scope here and documented in the module
 * README and `.local-docs/acceptance/android-performance-note.md`.
 *
 * All corpus text is synthetic. No secrets or user content.
 */
class HighlightSpanMapperBenchmarkTest {

    // 4000 UTF-16 chars, one token every 8 chars, one span every 8 chars.
    private val corpusChars = 4_000
    private val spanStepChars = 8
    private val spanLengthChars = 4
    private val warmupRuns = 10
    private val measuredRuns = 15

    private fun asciiCode(): String = "val x0 = 0; // ascii\n".let { line ->
        buildString {
            while (length < corpusChars) append(line)
        }.substring(0, corpusChars)
    }

    /**
     * Identical UTF-16 length to [asciiCode] but every token mixes CJK (3 UTF-8
     * bytes each) and an emoji (4 UTF-8 bytes, 2 UTF-16 units).
     */
    private fun multibyteCode(): String = "ab\u4e2d\u6587\uD83D\uDE00cd".let { token ->
        buildString {
            while (length < corpusChars) append(token)
        }.substring(0, corpusChars / token.length * token.length)
    }

    private fun spansFor(code: String): List<MarkdownHighlightSpan> {
        // Build byte offsets from the same mapping table the renderer uses; the
        // mapper is the code under test, so a table bug would surface in the
        // correctness assertions below.
        val charToByte = HighlightSpanMapper.charToByteOffsets(code)
        val kinds = MarkdownHighlightKind.entries
        val spans = ArrayList<MarkdownHighlightSpan>(code.length / spanStepChars + 1)
        var index = 0
        while (index + spanLengthChars <= code.length) {
            val start = charToByte[index]
            val end = charToByte[index + spanLengthChars]
            if (end > start) {
                spans.add(MarkdownHighlightSpan(start, end, kinds[spans.size % kinds.size]))
            }
            index += spanStepChars
        }
        return spans
    }

    private fun bestNanosPerRun(block: () -> Unit): Long {
        repeat(warmupRuns) { block() }
        var best = Long.MAX_VALUE
        repeat(measuredRuns) {
            val start = System.nanoTime()
            block()
            val elapsed = System.nanoTime() - start
            if (elapsed < best) best = elapsed
        }
        return best
    }

    @Test
    fun `ascii mapping keeps pace with multibyte mapping`() {
        val ascii = asciiCode()
        val multibyte = multibyteCode()
        assertEquals(ascii.length, multibyte.length, "corpora must have identical char length")

        val asciiSpans = spansFor(ascii)
        val multibyteSpans = spansFor(multibyte)
        assertEquals(
            asciiSpans.size,
            multibyteSpans.size,
            "corpora must exercise the same number of spans",
        )

        val asciiMapped = HighlightSpanMapper.mapSpans(ascii, asciiSpans)
        val multibyteMapped = HighlightSpanMapper.mapSpans(multibyte, multibyteSpans)
        assertEquals(asciiSpans.size, asciiMapped.size)
        assertEquals(multibyteSpans.size, multibyteMapped.size)
        assertEquals(0, asciiMapped.first().start)
        assertEquals(asciiSpans.last().end, asciiMapped.last().end)

        val asciiNanos = bestNanosPerRun { HighlightSpanMapper.mapSpans(ascii, asciiSpans) }
        val multibyteNanos = bestNanosPerRun { HighlightSpanMapper.mapSpans(multibyte, multibyteSpans) }
        val asciiNsPerChar = asciiNanos.toDouble() / ascii.length
        val multibyteNsPerChar = multibyteNanos.toDouble() / multibyte.length
        println(
            "[stream-markdown-bench] byte->char map ascii: " +
                "%.2f ns/char (%.3f ms for %d chars, %d spans)".format(
                    asciiNsPerChar,
                    asciiNanos / 1_000_000.0,
                    ascii.length,
                    asciiSpans.size,
                ),
        )
        println(
            "[stream-markdown-bench] byte->char map multibyte (CJK+emoji): " +
                "%.2f ns/char (%.3f ms for %d chars, %d spans)".format(
                    multibyteNsPerChar,
                    multibyteNanos / 1_000_000.0,
                    multibyte.length,
                    multibyteSpans.size,
                ),
        )

        // The pure-ASCII path is O(1) per span with no table; it must not be
        // slower than the multibyte path by more than a generous factor, and
        // both must stay under a load-tolerant ceiling (2 µs/char).
        assertTrue(
            asciiNsPerChar <= multibyteNsPerChar * 2.0 + 50.0,
            "ASCII mapping (%.2f ns/char) is more than 2x the multibyte path (%.2f ns/char)"
                .format(asciiNsPerChar, multibyteNsPerChar),
        )
        assertTrue(
            asciiNsPerChar < ABSOLUTE_NS_PER_CHAR_CEILING,
            "ASCII mapping exceeded the %.0f ns/char ceiling: %.2f".format(
                ABSOLUTE_NS_PER_CHAR_CEILING,
                asciiNsPerChar,
            ),
        )
        assertTrue(
            multibyteNsPerChar < ABSOLUTE_NS_PER_CHAR_CEILING,
            "multibyte mapping exceeded the %.0f ns/char ceiling: %.2f".format(
                ABSOLUTE_NS_PER_CHAR_CEILING,
                multibyteNsPerChar,
            ),
        )
    }

    @Test
    fun `ir to annotated string maps 200 blocks and 2000 spans correctly`() {
        val theme = StreamMarkdownTheme.fromPalette(lightColorScheme(), dark = false)
        val config = StreamMarkdownConfig()
        val document = syntheticDocument()
        assertTrue(document.blocks.size >= 200, "need >= 200 blocks, got ${document.blocks.size}")
        val spanCount = document.blocks.sumOf { block ->
            (block.kind as? MarkdownBlockKind.Code)?.spans?.size ?: 0
        }
        assertTrue(spanCount >= 2000, "need >= 2000 highlight spans, got $spanCount")

        val nanos = bestNanosPerRun {
            document.blocks.forEach { block ->
                when (val kind = block.kind) {
                    is MarkdownBlockKind.Code -> HighlightSpanMapper.toAnnotatedString(
                        code = kind.content,
                        spans = kind.spans,
                        syntax = theme.syntax,
                    )

                    is MarkdownBlockKind.Paragraph -> InlineTextModelBuilder.build(
                        spans = kind.inlines,
                        theme = theme,
                        config = config,
                    )

                    else -> Unit
                }
            }
        }

        // Correctness: every code block round-trips its text, every mapped span is
        // inside the block and non-empty, and the ASCII fast path is drift-free.
        document.blocks.forEach { block ->
            if (block.kind is MarkdownBlockKind.Code) {
                val kind = block.kind
                val annotated = HighlightSpanMapper.toAnnotatedString(
                    code = kind.content,
                    spans = kind.spans,
                    syntax = theme.syntax,
                )
                assertEquals(kind.content, annotated.text)
                assertEquals(kind.spans.size, annotated.spanStyles.size)
                val mapped = HighlightSpanMapper.mapSpans(kind.content, kind.spans)
                assertEquals(kind.spans.size, mapped.size)
                mapped.forEach { span ->
                    assertTrue(span.start in 0..kind.content.length)
                    assertTrue(span.end in (span.start + 1)..kind.content.length)
                }
                if (HighlightSpanMapper.isAscii(kind.content)) {
                    assertEquals(
                        kind.spans.map { it.start to it.end },
                        mapped.map { it.start to it.end },
                        "ASCII byte offsets must equal char offsets",
                    )
                }
            }
        }

        val millis = nanos / 1_000_000.0
        println(
            "[stream-markdown-bench] IR->AnnotatedString: " +
                "%.3f ms for %d blocks and %d spans".format(millis, document.blocks.size, spanCount),
        )
        assertTrue(
            millis < DOCUMENT_MAPPING_MILLIS_CEILING,
            "document mapping took %.1f ms, ceiling is %.0f ms".format(
                millis,
                DOCUMENT_MAPPING_MILLIS_CEILING,
            ),
        )
    }

    @Test
    fun `arena resolver handles deep and wide synthetic arenas`() {
        val document = syntheticArena(depth = 40, width = 400)
        assertTrue(document.blocks.size >= 400)

        val nanos = bestNanosPerRun {
            val roots = ArenaResolver(document).roots()
            assertTrue(roots.size >= 1)
        }
        val millis = nanos / 1_000_000.0
        println(
            "[stream-markdown-bench] ArenaResolver deep+wide: " +
                "%.3f ms for %d blocks (%d roots, depth 40, width 400)".format(
                    millis,
                    document.blocks.size,
                    document.rootIds.size,
                ),
        )
        assertTrue(
            millis < ARENA_RESOLUTION_MILLIS_CEILING,
            "arena resolution took %.1f ms, ceiling is %.0f ms".format(
                millis,
                ARENA_RESOLUTION_MILLIS_CEILING,
            ),
        )

        // Cycle guard: a self-referential quote resolves once and stops.
        val cyclic = MarkdownDocument(
            blocks = listOf(
                MarkdownBlock(1uL, MarkdownBlockKind.Quote(alert = null, childBlockIds = listOf(1))),
            ),
            rootIds = listOf(0),
        )
        val roots = ArenaResolver(cyclic).roots()
        assertEquals(1, roots.size)
        assertTrue(roots.single().children.isEmpty())
    }

    /** 120 code blocks x 20 spans + 80 paragraphs x 4 spans = 200 blocks / 2720 spans. */
    private fun syntheticDocument(): MarkdownDocument {
        val blocks = ArrayList<MarkdownBlock>(200)
        val rootIds = ArrayList<Int>(200)
        val asciiLine = "val value_%d = compute(%d) // comment\n"
        repeat(120) { index ->
            val content = buildString {
                repeat(20) { line ->
                    append(asciiLine.format(line + index * 20, line))
                }
            }
            val spans = spansFor(content).take(20)
            rootIds.add(blocks.size)
            blocks.add(
                MarkdownBlock(
                    stableId = (blocks.size + 1).toULong(),
                    kind = MarkdownBlockKind.Code(
                        language = "kotlin",
                        content = content,
                        spans = spans,
                        isClosed = true,
                    ),
                ),
            )
        }
        repeat(80) { index ->
            val inlines = listOf(
                MarkdownInlineSpan(MarkdownInlineKind.Text("Paragraph $index with ")),
                MarkdownInlineSpan(MarkdownInlineKind.Code("inline_code_$index")),
                MarkdownInlineSpan(MarkdownInlineKind.Text(" and a ")),
                MarkdownInlineSpan(
                    MarkdownInlineKind.Text("link"),
                    link = com.whalerein.streammarkdown.model.MarkdownInlineLink(
                        "https://example.test/$index",
                        allowed = true,
                    ),
                ),
            )
            rootIds.add(blocks.size)
            blocks.add(
                MarkdownBlock(
                    stableId = (blocks.size + 1).toULong(),
                    kind = MarkdownBlockKind.Paragraph(inlines = inlines),
                ),
            )
        }
        return MarkdownDocument(blocks = blocks, rootIds = rootIds)
    }

    /** One deep quote chain plus [width] sibling paragraphs/child quotes. */
    private fun syntheticArena(depth: Int, width: Int): MarkdownDocument {
        val blocks = ArrayList<MarkdownBlock>(width + depth)
        val rootIds = ArrayList<Int>(width)
        var chainChild = -1
        repeat(depth) {
            rootIds.add(blocks.size)
            blocks.add(
                MarkdownBlock(
                    stableId = (blocks.size + 1).toULong(),
                    kind = MarkdownBlockKind.Quote(
                        alert = null,
                        childBlockIds = if (chainChild >= 0) listOf(chainChild) else emptyList(),
                    ),
                ),
            )
            chainChild = blocks.size - 1
        }
        repeat(width) {
            rootIds.add(blocks.size)
            blocks.add(
                MarkdownBlock(
                    stableId = (blocks.size + 1).toULong(),
                    kind = MarkdownBlockKind.Paragraph(
                        inlines = listOf(MarkdownInlineSpan(MarkdownInlineKind.Text("row $it"))),
                    ),
                ),
            )
        }
        return MarkdownDocument(blocks = blocks, rootIds = rootIds)
    }

    private companion object {
        /** 2 µs/char is ~100x the observed cost, so a loaded host cannot flake. */
        const val ABSOLUTE_NS_PER_CHAR_CEILING = 2_000.0
        const val DOCUMENT_MAPPING_MILLIS_CEILING = 5_000.0
        const val ARENA_RESOLUTION_MILLIS_CEILING = 2_000.0
    }
}
