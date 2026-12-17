package com.whalerein.streammarkdown.highlight

import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.theme.SyntaxColorScheme
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/**
 * UTF-8 byte offset -> UTF-16 char offset mapping.
 *
 * The core emits byte offsets into UTF-8 strings; Compose indexes UTF-16 code
 * units. These tests prove zero drift for ASCII, Chinese, emoji and mixed text.
 */
class HighlightSpanMapperTest {

    private fun bytes(code: String, charIndex: Int): Int =
        code.substring(0, charIndex).toByteArray(Charsets.UTF_8).size

    private fun spanOn(code: String, charStart: Int, charEnd: Int, kind: MarkdownHighlightKind): MarkdownHighlightSpan =
        MarkdownHighlightSpan(bytes(code, charStart), bytes(code, charEnd), kind)

    @Test
    fun `ascii offsets pass through unchanged`() {
        val code = "let value = 42;"
        val spans = listOf(
            MarkdownHighlightSpan(0, 3, MarkdownHighlightKind.Keyword),
            MarkdownHighlightSpan(4, 9, MarkdownHighlightKind.Variable),
            MarkdownHighlightSpan(12, 14, MarkdownHighlightKind.Number),
        )
        val mapped = HighlightSpanMapper.mapSpans(code, spans)
        assertEquals(listOf(0 to 3, 4 to 9, 12 to 14), mapped.map { it.start to it.end })
        assertTrue(HighlightSpanMapper.isAscii(code))
    }

    @Test
    fun `chinese comment offsets map without drift`() {
        val code = "// 中文注释\nfn main() {}"
        // "// " is 3 bytes; 中文注释 is 12 bytes (4 CJK chars x 3 bytes).
        val mapped = HighlightSpanMapper.mapSpans(
            code,
            listOf(MarkdownHighlightSpan(3, 15, MarkdownHighlightKind.Comment)),
        )
        assertEquals(1, mapped.size)
        assertEquals(3, mapped[0].start)
        assertEquals(7, mapped[0].end)
        assertEquals("中文注释", code.substring(mapped[0].start, mapped[0].end))
    }

    @Test
    fun `emoji offsets map across surrogate pairs`() {
        val code = "val emoji = \"\uD83D\uDE00\";"
        val emojiStart = code.indexOf('\uD83D')
        val span = spanOn(code, emojiStart, emojiStart + 2, MarkdownHighlightKind.String)
        val mapped = HighlightSpanMapper.mapSpans(code, listOf(span))
        assertEquals(1, mapped.size)
        // The emoji occupies one UTF-8 scalar (4 bytes) and two UTF-16 units.
        assertEquals(emojiStart, mapped[0].start)
        assertEquals(emojiStart + 2, mapped[0].end)
        assertEquals("\uD83D\uDE00", code.substring(mapped[0].start, mapped[0].end))
        assertEquals(4, span.end - span.start)
    }

    @Test
    fun `mixed ascii cjk and emoji mapping hits every code point boundary`() {
        val code = "fn 函数(参数: \"\uD83D\uDE80\") -> 结果 {}\n// 结束"
        val table = HighlightSpanMapper.charToByteOffsets(code)
        var charIndex = 0
        while (charIndex <= code.length) {
            if (charIndex < code.length && Character.isLowSurrogate(code[charIndex])) {
                // Interior of a surrogate pair is not a byte-offset boundary.
                charIndex++
                continue
            }
            val byteOffset = bytes(code, charIndex)
            assertEquals(charIndex, HighlightSpanMapper.charIndexForByteOffset(table, byteOffset))
            charIndex++
        }
        assertEquals(code.toByteArray(Charsets.UTF_8).size, HighlightSpanMapper.utf8ByteLength(code))
        assertEquals(code.toByteArray(Charsets.UTF_8).size, table.last())
    }

    @Test
    fun `spans clamp out of range offsets and drop empty ranges`() {
        val code = "abc"
        val mapped = HighlightSpanMapper.mapSpans(
            code,
            listOf(
                MarkdownHighlightSpan(0, 2, MarkdownHighlightKind.Keyword),
                MarkdownHighlightSpan(2, 2, MarkdownHighlightKind.Number),
                MarkdownHighlightSpan(1, 999, MarkdownHighlightKind.String),
            ),
        )
        assertEquals(listOf(0 to 2, 1 to 3), mapped.map { it.start to it.end })
    }

    @Test
    fun `annotated string carries the 19 slot palette colors`() {
        val code = "fn main() { // comment\n    let s = \"x\";\n}"
        val spans = listOf(
            spanOn(code, 0, 2, MarkdownHighlightKind.Keyword),
            spanOn(code, 3, 7, MarkdownHighlightKind.Function),
            spanOn(code, 12, 23, MarkdownHighlightKind.Comment),
            spanOn(code, 32, 35, MarkdownHighlightKind.String),
        )
        val annotated = HighlightSpanMapper.toAnnotatedString(code, spans, SyntaxColorScheme.Light)
        assertEquals(code, annotated.text)
        assertEquals(4, annotated.spanStyles.size)
        val colors = annotated.spanStyles.map { it.item.color }.toSet()
        assertEquals(4, colors.size)
        assertEquals(
            SyntaxColorScheme.Light.keyword,
            annotated.spanStyles.first().item.color,
        )
    }

    @Test
    fun `every highlight kind maps to exactly one syntax slot`() {
        val syntax = SyntaxColorScheme.Dark
        val colors = MarkdownHighlightKind.entries.map { syntax.colorFor(it) }
        assertEquals(MarkdownHighlightKind.entries.size, colors.size)
        assertEquals(19, colors.size)
    }

    @Test
    fun `diff tints follow line ranges`() {
        val content = "+added\n-removed\n@@ hunk @@\n context\n"
        val spans = listOf(
            spanOn(content, 0, 6, MarkdownHighlightKind.DiffAdd),
            spanOn(content, 7, 15, MarkdownHighlightKind.DiffDelete),
            spanOn(content, 16, 26, MarkdownHighlightKind.DiffHunk),
        )
        val kinds = DiffLineTints.lineKinds(content, spans)
        assertEquals(
            listOf(
                MarkdownHighlightKind.DiffAdd,
                MarkdownHighlightKind.DiffDelete,
                MarkdownHighlightKind.DiffHunk,
                null,
            ),
            kinds,
        )
    }

    @Test
    fun `no spans means no tints and no styled annotations`() {
        assertTrue(DiffLineTints.lineKinds("plain\ncode", emptyList()).all { it == null })
        val annotated = HighlightSpanMapper.toAnnotatedString("plain", emptyList(), SyntaxColorScheme.Light)
        assertEquals("plain", annotated.text)
        assertTrue(annotated.spanStyles.isEmpty())
    }
}
