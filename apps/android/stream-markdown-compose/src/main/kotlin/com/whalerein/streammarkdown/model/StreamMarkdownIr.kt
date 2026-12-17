package com.whalerein.streammarkdown.model

/**
 * Platform-neutral Kotlin mirror of the `stream_markdown_core` arena IR.
 *
 * The renderer never sees UniFFI types: a host adapter maps the generated
 * `com.whalerein.android.corebridge.Markdown*` records into these classes. That
 * keeps this module usable from any host (WhaleRein, other apps, a preview
 * gallery) without the Rust bridge on the classpath.
 *
 * Field names mirror the frozen Rust IR. Offsets in [MarkdownHighlightSpan] are
 * UTF-8 **byte** offsets into the highlighted string, exactly like the core IR.
 */
data class MarkdownParseOptions(
    val streaming: Boolean = false,
    val enableMath: Boolean = true,
    val enableTables: Boolean = true,
    val enableTasklists: Boolean = true,
    val enableAlerts: Boolean = true,
    val enableDetails: Boolean = true,
    val enableHighlight: Boolean = true,
    val enabledLanguages: List<String>? = null,
    val allowedLinkSchemes: List<String> = listOf("http", "https", "mailto"),
    val maxNestingDepth: Int = 16,
    val maxHighlightBytes: Int = 32_768,
) {
    companion object {
        @JvmField
        val Default: MarkdownParseOptions = MarkdownParseOptions()
    }
}

/** A parsed document: a flat block arena plus the ordered root block ids. */
data class MarkdownDocument(
    val blocks: List<MarkdownBlock>,
    val rootIds: List<Int>,
) {
    companion object {
        @JvmField
        val Empty: MarkdownDocument = MarkdownDocument(emptyList(), emptyList())
    }
}

/**
 * One arena entry. [stableId] is unique per document and stable under streaming
 * append, so it is safe to use as a Compose key.
 */
data class MarkdownBlock(
    val stableId: ULong,
    val kind: MarkdownBlockKind,
)

sealed interface MarkdownBlockKind {
    data class Paragraph(val inlines: List<MarkdownInlineSpan>) : MarkdownBlockKind

    data class Heading(val level: Int, val inlines: List<MarkdownInlineSpan>) : MarkdownBlockKind

    data class ListBlock(
        val ordered: Boolean,
        val startIndex: Int,
        val items: List<MarkdownListItem>,
    ) : MarkdownBlockKind

    data class Quote(
        val alert: MarkdownAlertKind?,
        val childBlockIds: List<Int>,
    ) : MarkdownBlockKind

    data object Rule : MarkdownBlockKind

    data class Code(
        val language: String?,
        val content: String,
        val spans: List<MarkdownHighlightSpan>,
        val isClosed: Boolean,
    ) : MarkdownBlockKind

    data class Table(
        val alignments: List<MarkdownTableAlignment>,
        val headers: List<List<MarkdownInlineSpan>>,
        val rows: List<List<List<MarkdownInlineSpan>>>,
    ) : MarkdownBlockKind

    data class MathBlock(
        val latex: String,
        val isClosed: Boolean,
    ) : MarkdownBlockKind

    data class Details(
        val summary: List<MarkdownInlineSpan>,
        val childBlockIds: List<Int>,
    ) : MarkdownBlockKind

    data class FootnoteDefinition(
        val label: String,
        val childBlockIds: List<Int>,
    ) : MarkdownBlockKind
}

/** A list item. `checked == null` is a plain item; otherwise it is a task item. */
data class MarkdownListItem(
    val checked: Boolean?,
    val childBlockIds: List<Int>,
)

/** One flat inline span; styles and links are additive instead of recursive. */
data class MarkdownInlineSpan(
    val kind: MarkdownInlineKind,
    val style: MarkdownInlineStyle = MarkdownInlineStyle(),
    val link: MarkdownInlineLink? = null,
)

data class MarkdownInlineStyle(
    val bold: Boolean = false,
    val italic: Boolean = false,
    val strikethrough: Boolean = false,
)

/** A link target and whether the core link policy allows opening it. */
data class MarkdownInlineLink(
    val url: String,
    val allowed: Boolean,
)

sealed interface MarkdownInlineKind {
    data class Text(val value: String) : MarkdownInlineKind

    data object SoftBreak : MarkdownInlineKind

    data object HardBreak : MarkdownInlineKind

    data class Code(val value: String) : MarkdownInlineKind

    data class Math(val latex: String) : MarkdownInlineKind

    data class Image(val alt: String, val url: String) : MarkdownInlineKind

    data class FootnoteRef(val label: String) : MarkdownInlineKind
}

enum class MarkdownAlertKind { Note, Tip, Important, Warning, Caution }

enum class MarkdownTableAlignment { None, Left, Center, Right }

/**
 * A syntax highlight range. [start] and [end] are UTF-8 **byte** offsets into the
 * code string; [HighlightSpanMapper] converts them to UTF-16 indices for Compose.
 */
data class MarkdownHighlightSpan(
    val start: Int,
    val end: Int,
    val kind: MarkdownHighlightKind,
)

/** The 19 highlight slots rendered by [com.whalerein.streammarkdown.theme.SyntaxColorScheme]. */
enum class MarkdownHighlightKind {
    Keyword,
    Type,
    Function,
    Method,
    Property,
    Variable,
    Parameter,
    String,
    Escape,
    Number,
    Constant,
    Comment,
    Operator,
    Punctuation,
    Attribute,
    Tag,
    DiffAdd,
    DiffDelete,
    DiffHunk,
}

/**
 * Host-supplied parser seam. WhaleRein supplies a Rust-backed adapter; tests and
 * previews can supply a fake in-memory parser. Implementations must be cheap and
 * thread-safe: the renderer may call [parse] on every streaming frame.
 */
fun interface MarkdownParser {
    fun parse(text: String, options: MarkdownParseOptions): MarkdownDocument
}

/**
 * Optional extension for parsers that cache committed documents and support
 * sub-millisecond synchronous parsing once warmed up, avoiding a 0-height
 * first-frame flash while scrolling conversation history.
 */
interface CachingMarkdownParser : MarkdownParser {
    fun cached(text: String, options: MarkdownParseOptions): MarkdownDocument?
    val isReadyForSyncParse: Boolean
}
