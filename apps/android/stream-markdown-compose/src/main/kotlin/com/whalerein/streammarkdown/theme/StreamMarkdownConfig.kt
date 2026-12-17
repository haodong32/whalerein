package com.whalerein.streammarkdown.theme

import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import com.whalerein.streammarkdown.math.MathRenderer
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.model.MarkdownParser

/**
 * Host-supplied copy for the interactive code/math/table controls.
 *
 * The module ships English defaults so it can be embedded anywhere; WhaleRein
 * maps these strings to its own localized resources. `%d` placeholders are filled
 * with `String.format`, so hosts must keep them when translating.
 */
@Immutable
data class StreamMarkdownCopy(
    val copy: String = "Copy",
    val copied: String = "Copied",
    val copyCode: String = "Copy code",
    val collapse: String = "Collapse",
    val expand: String = "Expand",
    val wrapLines: String = "Wrap lines",
    val unwrapLines: String = "No wrap",
    val fullScreen: String = "Full screen",
    val close: String = "Close",
    val copyLatex: String = "Copy LaTeX",
    val showMoreLines: String = "Show all %d lines",
    val showFewerLines: String = "Show fewer lines",
    val showMoreRows: String = "Show all %d rows",
    val showFewerRows: String = "Show fewer rows",
    val codeBlock: String = "Code",
    val footnote: String = "Footnote: %s",
    val table: String = "Table",
    val math: String = "Formula",
    val alertNote: String = "Note",
    val alertTip: String = "Tip",
    val alertImportant: String = "Important",
    val alertWarning: String = "Warning",
    val alertCaution: String = "Caution",
    val streamingFormula: String = "Formula is still streaming",
    val imageAltFallback: String = "Image",
)

/**
 * Renderer configuration. All host-specific behavior (parsing, copy, link
 * opening, math typesetting, custom blocks) is injected here; the module stays
 * free of business logic and Android OS integration.
 *
 * @property parser host parser used by the `text` entry point. When null the
 *   `LocalMarkdownParser` CompositionLocal is consulted and, failing that, the
 *   raw text is rendered as selectable body text.
 * @property foldCodeLineThreshold code blocks longer than this fold by default
 *   (25 per the product contract; a value `<= 0` disables folding).
 * @property foldTableRowThreshold tables taller than this fold by default
 *   (30 per the product contract; a value `<= 0` disables folding).
 * @property customCodeBlock intercepts a code block by language. Return true to
 *   take over rendering, false to use the built-in block.
 * @property fallbackHighlighter used when the parsed block carries no spans, for
 *   example a language the Rust registry does not know.
 * @property onCopyCode invoked by the copy affordances; when null they are hidden.
 * @property onCopyLatex invoked by the long-press/Long-press "copy LaTeX" affordance.
 * @property onOpenLink invoked for links the core marked as allowed.
 */
@Immutable
data class StreamMarkdownConfig(
    val parser: MarkdownParser? = null,
    val foldCodeLineThreshold: Int = DEFAULT_CODE_FOLD_LINES,
    val foldTableRowThreshold: Int = DEFAULT_TABLE_FOLD_ROWS,
    val showLineNumbers: Boolean = true,
    val mathRenderer: MathRenderer? = null,
    val customCodeBlock: (@Composable (language: String?, content: String) -> Boolean)? = null,
    val fallbackHighlighter: ((code: String, language: String?) -> List<MarkdownHighlightSpan>)? = null,
    val onOpenLink: ((url: String) -> Unit)? = null,
    val onCopyCode: ((code: String) -> Unit)? = null,
    val onCopyLatex: ((latex: String) -> Unit)? = null,
    val copy: StreamMarkdownCopy = StreamMarkdownCopy(),
    /** Streaming refresh budget; 33 ms is roughly 30 Hz. */
    val streamingFrameIntervalMillis: Long = DEFAULT_STREAMING_FRAME_MILLIS,
    /** Hard stop for arena recursion; the core flattens at 16 by default. */
    val maxArenaDepth: Int = DEFAULT_MAX_ARENA_DEPTH,
    /** Wrap plain paragraphs in `SelectionContainer` for free text selection. */
    val selectableText: Boolean = true,
) {
    companion object {
        const val DEFAULT_CODE_FOLD_LINES: Int = 25
        const val DEFAULT_TABLE_FOLD_ROWS: Int = 30
        const val DEFAULT_STREAMING_FRAME_MILLIS: Long = 33L
        const val DEFAULT_MAX_ARENA_DEPTH: Int = 32
    }
}

/**
 * Host parser seam. `StreamMarkdown` resolves the parser from
 * `config.parser` first, then from this local, so an app can provide one parser
 * for a whole conversation screen.
 */
val LocalMarkdownParser = staticCompositionLocalOf<MarkdownParser?> { null }

/** Config seam for nested custom slots that need host callbacks. */
val LocalStreamMarkdownConfig = staticCompositionLocalOf { StreamMarkdownConfig() }

/** Copy seam for nested custom slots. */
val LocalStreamMarkdownCopy = staticCompositionLocalOf { StreamMarkdownCopy() }
