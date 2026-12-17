package com.whalerein.streammarkdown.highlight

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.text.font.FontStyle
import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.theme.SyntaxColorScheme

/** A highlight range translated from UTF-8 byte offsets to UTF-16 indices. */
data class MappedHighlightSpan(
    val start: Int,
    val end: Int,
    val kind: MarkdownHighlightKind,
)

/**
 * Translates the core highlighter's UTF-8 **byte** offsets into Compose's UTF-16
 * `Char` indices.
 *
 * The core emits byte offsets because Rust strings are UTF-8. Compose indexes
 * `String` in UTF-16 code units, so Chinese comments (3 bytes per character) and
 * emoji (4 bytes per scalar, 2 UTF-16 units) would drift by one or more columns
 * if passed through directly.
 *
 * Two paths:
 * - pure ASCII: `byteOffset == charIndex` for every span, so no table is built
 *   and each span is mapped in O(1);
 * - multibyte: one O(n) scan builds a code-unit -> byte-offset prefix table, then
 *   each span boundary is located with a binary search. Total O(n + spans log n)
 *   and zero drift at every code-point boundary.
 */
object HighlightSpanMapper {

    /** True when [text] contains only single-byte UTF-8 code units. */
    fun isAscii(text: String): Boolean {
        for (index in text.indices) {
            if (text[index].code > 0x7F) return false
        }
        return true
    }

    /**
     * Maps every span to UTF-16 indices, dropping spans that collapse to an empty
     * range and clamping out-of-range offsets (defensive: parser bugs must never
     * crash the UI).
     */
    fun mapSpans(code: String, spans: List<MarkdownHighlightSpan>): List<MappedHighlightSpan> {
        if (spans.isEmpty()) return emptyList()
        if (isAscii(code)) {
            val limit = code.length
            return spans.mapNotNull { span ->
                val start = span.start.coerceIn(0, limit)
                val end = span.end.coerceIn(0, limit)
                if (end <= start) null else MappedHighlightSpan(start, end, span.kind)
            }
        }
        val charToByte = charToByteOffsets(code)
        val limit = code.length
        return spans.mapNotNull { span ->
            val start = charIndexForByteOffset(charToByte, span.start.coerceAtLeast(0)).coerceIn(0, limit)
            val end = charIndexForByteOffset(charToByte, span.end.coerceAtLeast(0)).coerceIn(0, limit)
            if (end <= start) null else MappedHighlightSpan(start, end, span.kind)
        }
    }

    /**
     * Builds the `code-unit index -> UTF-8 byte offset` prefix table. Entry
     * `i` is the byte offset where the code unit at index `i` starts; the extra
     * final entry is the total byte length. Surrogate pairs share one scalar, so
     * both code units map to the same starting byte offset.
     */
    fun charToByteOffsets(code: String): IntArray {
        val table = IntArray(code.length + 1)
        var charIndex = 0
        var byteOffset = 0
        while (charIndex < code.length) {
            val codePoint = code.codePointAt(charIndex)
            val charCount = Character.charCount(codePoint)
            val byteCount = utf8Length(codePoint)
            table[charIndex] = byteOffset
            // The low surrogate of a pair has no boundary of its own; point it
            // at the end of the scalar so boundary lookups stay unambiguous and
            // monotonic (a span can never start between the two UTF-16 units).
            if (charCount == 2) table[charIndex + 1] = byteOffset + byteCount
            charIndex += charCount
            byteOffset += byteCount
            table[charIndex] = byteOffset
        }
        return table
    }

    /**
     * Largest index `i` with `table[i] <= byteOffset`, i.e. the UTF-16 index of
     * the code-point boundary at or before the byte offset. Offsets past the end
     * clamp to the string length.
     */
    fun charIndexForByteOffset(table: IntArray, byteOffset: Int): Int {
        if (table.isEmpty()) return 0
        if (byteOffset <= table[0]) return 0
        val last = table.size - 1
        if (byteOffset >= table[last]) return last
        var low = 0
        var high = last
        while (low < high) {
            val mid = (low + high + 1) ushr 1
            if (table[mid] <= byteOffset) low = mid else high = mid - 1
        }
        return low
    }

    /**
     * Converts [code] plus byte-offset spans into an [AnnotatedString] using the
     * theme's 19-slot [syntax] palette. Comments render italic and punctuation
     * inherits the body color so dense code stays readable.
     */
    fun toAnnotatedString(
        code: String,
        spans: List<MarkdownHighlightSpan>,
        syntax: SyntaxColorScheme,
        baseStyle: SpanStyle = SpanStyle(),
    ): AnnotatedString {
        val mapped = mapSpans(code, spans)
        if (mapped.isEmpty() && baseStyle == SpanStyle()) return AnnotatedString(code)
        return buildAnnotatedString {
            if (baseStyle == SpanStyle()) {
                append(code)
            } else {
                withStyle(baseStyle) { append(code) }
            }
            mapped.forEach { span ->
                addStyle(
                    style = styleFor(span.kind, syntax),
                    start = span.start,
                    end = span.end,
                )
            }
        }
    }

    /** The `SpanStyle` for one highlight slot. */
    fun styleFor(kind: MarkdownHighlightKind, syntax: SyntaxColorScheme): SpanStyle {
        val color = syntax.colorFor(kind)
        return when (kind) {
            MarkdownHighlightKind.Comment -> SpanStyle(color = color, fontStyle = FontStyle.Italic)
            MarkdownHighlightKind.DiffAdd,
            MarkdownHighlightKind.DiffDelete,
            MarkdownHighlightKind.DiffHunk,
            -> SpanStyle(color = color)
            MarkdownHighlightKind.Punctuation -> SpanStyle(color = color)
            else -> SpanStyle(color = color)
        }
    }

    /** UTF-8 encoded length of [code] without allocating a byte array. */
    fun utf8ByteLength(code: String): Int {
        var bytes = 0
        var charIndex = 0
        while (charIndex < code.length) {
            val codePoint = code.codePointAt(charIndex)
            bytes += utf8Length(codePoint)
            charIndex += Character.charCount(codePoint)
        }
        return bytes
    }

    private fun utf8Length(codePoint: Int): Int = when {
        codePoint < 0x80 -> 1
        codePoint < 0x800 -> 2
        codePoint < 0x10000 -> 3
        else -> 4
    }
}

/**
 * Per-line tint for unified diff code blocks.
 *
 * The core's `diff` highlighter marks whole lines with [MarkdownHighlightKind.DiffAdd],
 * [MarkdownHighlightKind.DiffDelete] or [MarkdownHighlightKind.DiffHunk]. This maps
 * those spans onto line indexes so `CodeBlock` can paint the row background.
 */
object DiffLineTints {

    /** Returns one tint kind per line of [content]; `null` means no tint. */
    fun lineKinds(content: String, spans: List<MarkdownHighlightSpan>): List<MarkdownHighlightKind?> {
        if (content.isEmpty()) return emptyList()
        val lineStarts = lineStartCharOffsets(content)
        // A trailing newline starts an empty final line; display folds it away,
        // so tints have one entry per displayed line.
        val lineCount = if (content.endsWith('\n')) lineStarts.size - 1 else lineStarts.size
        val mapped = HighlightSpanMapper.mapSpans(content, spans)
            .filter { it.kind.isDiffKind() }
        if (mapped.isEmpty()) return List(lineCount) { null }
        val kinds = arrayOfNulls<MarkdownHighlightKind>(lineCount)
        mapped.forEach { span ->
            val firstLine = lineIndexForCharOffset(lineStarts, span.start)
            val lastLine = lineIndexForCharOffset(lineStarts, (span.end - 1).coerceAtLeast(span.start))
            for (line in firstLine..lastLine) {
                if (line in kinds.indices) kinds[line] = span.kind
            }
        }
        return kinds.toList()
    }

    /** UTF-16 offsets of each line start, including a final empty line semantics. */
    fun lineStartCharOffsets(content: String): IntArray {
        val starts = ArrayList<Int>()
        starts.add(0)
        content.forEachIndexed { index, char ->
            if (char == '\n') starts.add(index + 1)
        }
        return starts.toIntArray()
    }

    fun lineIndexForCharOffset(lineStarts: IntArray, offset: Int): Int {
        if (lineStarts.isEmpty()) return 0
        var low = 0
        var high = lineStarts.lastIndex
        while (low < high) {
            val mid = (low + high + 1) ushr 1
            if (lineStarts[mid] <= offset) low = mid else high = mid - 1
        }
        return low
    }

    private fun MarkdownHighlightKind.isDiffKind(): Boolean = when (this) {
        MarkdownHighlightKind.DiffAdd,
        MarkdownHighlightKind.DiffDelete,
        MarkdownHighlightKind.DiffHunk,
        -> true

        else -> false
    }

    /** Tint color for a diff line kind, or null for ordinary lines. */
    fun tintColor(
        kind: MarkdownHighlightKind?,
        add: Color,
        delete: Color,
        hunk: Color,
    ): Color? = when (kind) {
        MarkdownHighlightKind.DiffAdd -> add
        MarkdownHighlightKind.DiffDelete -> delete
        MarkdownHighlightKind.DiffHunk -> hunk
        else -> null
    }
}
