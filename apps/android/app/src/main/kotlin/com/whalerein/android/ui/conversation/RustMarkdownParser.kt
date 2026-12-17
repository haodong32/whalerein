package com.whalerein.android.ui.conversation

import com.whalerein.android.corebridge.MarkdownAlertKind as FfiAlertKind
import com.whalerein.android.corebridge.MarkdownBlock as FfiBlock
import com.whalerein.android.corebridge.MarkdownBlockKind as FfiBlockKind
import com.whalerein.android.corebridge.MarkdownDocument as FfiDocument
import com.whalerein.android.corebridge.MarkdownHighlightKind as FfiHighlightKind
import com.whalerein.android.corebridge.MarkdownHighlightSpan as FfiHighlightSpan
import com.whalerein.android.corebridge.MarkdownInlineKind as FfiInlineKind
import com.whalerein.android.corebridge.MarkdownInlineLink as FfiInlineLink
import com.whalerein.android.corebridge.MarkdownInlineSpan as FfiInlineSpan
import com.whalerein.android.corebridge.MarkdownInlineStyle as FfiInlineStyle
import com.whalerein.android.corebridge.MarkdownListItem as FfiListItem
import com.whalerein.android.corebridge.MarkdownParseOptions as FfiParseOptions
import com.whalerein.android.corebridge.MarkdownTableAlignment as FfiTableAlignment
import com.whalerein.android.corebridge.defaultMarkdownParseOptions
import com.whalerein.android.corebridge.highlightCode
import com.whalerein.android.corebridge.parseMarkdown
import com.whalerein.android.corebridge.warmUpMath
import java.util.LinkedHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import com.whalerein.streammarkdown.model.CachingMarkdownParser
import com.whalerein.streammarkdown.model.MarkdownAlertKind
import com.whalerein.streammarkdown.model.MarkdownBlock
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.model.MarkdownInlineKind
import com.whalerein.streammarkdown.model.MarkdownInlineLink
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.model.MarkdownInlineStyle
import com.whalerein.streammarkdown.model.MarkdownListItem
import com.whalerein.streammarkdown.model.MarkdownParseOptions
import com.whalerein.streammarkdown.model.MarkdownParser
import com.whalerein.streammarkdown.model.MarkdownTableAlignment

/**
 * Rust-backed [MarkdownParser].
 *
 * This adapter intentionally lives in `:app`: `:stream-markdown-compose` must stay
 * free of `:core-bridge`, `:state` and `:app` so it can be published on its own.
 * The adapter maps the generated UniFFI records into the platform-neutral renderer
 * IR; the generated unsigned types (`ULong`, `UInt`, `UByte`) are widened to
 * `Int`/`ULong` here.
 *
 * [parse] is blocking: the renderer calls it from `Dispatchers.Default`, never
 * from composition. The first call initializes the process-wide Rust engine and
 * its highlight registry (a one-time cost); [warmUp] moves that cost to app
 * startup so it cannot land on the first transcript frame.
 */
object RustMarkdownParser : CachingMarkdownParser {

    private const val DOCUMENT_CACHE_CAPACITY = 128

    private val warmUpStarted = AtomicBoolean(false)
    private val readyForSync = AtomicBoolean(false)
    private val cacheLock = Any()
    private val documentCache = object : LinkedHashMap<CacheKey, MarkdownDocument>(
        DOCUMENT_CACHE_CAPACITY,
        0.75f,
        true,
    ) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<CacheKey, MarkdownDocument>?): Boolean =
            size > DOCUMENT_CACHE_CAPACITY
    }

    private data class CacheKey(val text: String, val options: MarkdownParseOptions)

    override val isReadyForSyncParse: Boolean
        get() = readyForSync.get()

    override fun cached(text: String, options: MarkdownParseOptions): MarkdownDocument? {
        if (options.streaming || text.isEmpty()) return null
        return synchronized(cacheLock) { documentCache[CacheKey(text, options)] }
    }

    override fun parse(text: String, options: MarkdownParseOptions): MarkdownDocument {
        if (!options.streaming && text.isNotEmpty()) {
            synchronized(cacheLock) { documentCache[CacheKey(text, options)] }?.let { return it }
        }
        val document = parseMarkdown(text, options.toProjection()).toIr()
        readyForSync.set(true)
        if (!options.streaming && text.isNotEmpty()) {
            synchronized(cacheLock) { documentCache[CacheKey(text, options)] = document }
        }
        return document
    }

    /** Host highlighter used when a parsed block carries no spans (unknown language). */
    fun highlight(code: String, language: String?): List<MarkdownHighlightSpan> =
        highlightCode(code, language).map { it.toIr() }

    /**
     * Builds the Rust engine off the main thread.
     *
     * The kernel configures its language registry eagerly on first use, which is a
     * one-time multi-second cost in debug builds. Call this from a background
     * dispatcher at app start (e.g. `Application.onCreate`) so a transcript render
     * never pays it. Safe to call repeatedly; failures are ignored because the
     * renderer degrades to raw text.
     */
    suspend fun warmUp() {
        if (!warmUpStarted.compareAndSet(false, true)) return
        withContext(Dispatchers.Default) {
            runCatching {
                parseMarkdown("", defaultMarkdownParseOptions())
                warmUpMath()
                readyForSync.set(true)
            }
        }
    }
}

private fun MarkdownParseOptions.toProjection(): FfiParseOptions =
    // Start from the kernel defaults so a new core option cannot silently diverge
    // from the projection: only the fields the renderer owns are copied in.
    defaultMarkdownParseOptions().copy(
        streaming = streaming,
        enableMath = enableMath,
        enableTables = enableTables,
        enableTasklists = enableTasklists,
        enableAlerts = enableAlerts,
        enableDetails = enableDetails,
        enableHighlight = enableHighlight,
        enabledLanguages = enabledLanguages,
        allowedLinkSchemes = allowedLinkSchemes,
        maxNestingDepth = maxNestingDepth.toUByte(),
        maxHighlightBytes = maxHighlightBytes.toUInt(),
    )

private fun FfiDocument.toIr(): MarkdownDocument = MarkdownDocument(
    blocks = blocks.map { it.toIr() },
    rootIds = rootIds.map { it.toInt() },
)

private fun FfiBlock.toIr(): MarkdownBlock = MarkdownBlock(
    stableId = stableId,
    kind = kind.toIr(),
)

private fun FfiBlockKind.toIr(): MarkdownBlockKind = when (this) {
    is FfiBlockKind.Paragraph -> MarkdownBlockKind.Paragraph(inlines = inlines.map { it.toIr() })
    is FfiBlockKind.Heading -> MarkdownBlockKind.Heading(
        level = level.toInt(),
        inlines = inlines.map { it.toIr() },
    )

    is FfiBlockKind.ListBlock -> MarkdownBlockKind.ListBlock(
        ordered = ordered,
        startIndex = startIndex.toInt(),
        items = items.map { it.toIr() },
    )

    is FfiBlockKind.Quote -> MarkdownBlockKind.Quote(
        alert = alert?.toIr(),
        childBlockIds = childBlockIds.map { it.toInt() },
    )

    FfiBlockKind.Rule -> MarkdownBlockKind.Rule
    is FfiBlockKind.Code -> MarkdownBlockKind.Code(
        language = language,
        content = content,
        spans = spans.map { it.toIr() },
        isClosed = isClosed,
    )

    is FfiBlockKind.Table -> MarkdownBlockKind.Table(
        alignments = alignments.map { it.toIr() },
        headers = headers.map { cell -> cell.map { it.toIr() } },
        rows = rows.map { row -> row.map { cell -> cell.map { it.toIr() } } },
    )

    is FfiBlockKind.MathBlock -> MarkdownBlockKind.MathBlock(
        latex = latex,
        isClosed = isClosed,
    )

    is FfiBlockKind.Details -> MarkdownBlockKind.Details(
        summary = summary.map { it.toIr() },
        childBlockIds = childBlockIds.map { it.toInt() },
    )

    is FfiBlockKind.FootnoteDefinition -> MarkdownBlockKind.FootnoteDefinition(
        label = label,
        childBlockIds = childBlockIds.map { it.toInt() },
    )
}

private fun FfiListItem.toIr(): MarkdownListItem = MarkdownListItem(
    checked = checked,
    childBlockIds = childBlockIds.map { it.toInt() },
)

private fun FfiInlineSpan.toIr(): MarkdownInlineSpan = MarkdownInlineSpan(
    kind = kind.toIr(),
    style = style.toIr(),
    link = link?.toIr(),
)

private fun FfiInlineStyle.toIr(): MarkdownInlineStyle = MarkdownInlineStyle(
    bold = bold,
    italic = italic,
    strikethrough = strikethrough,
)

private fun FfiInlineLink.toIr(): MarkdownInlineLink = MarkdownInlineLink(
    url = url,
    allowed = allowed,
)

private fun FfiInlineKind.toIr(): MarkdownInlineKind = when (this) {
    is FfiInlineKind.Text -> MarkdownInlineKind.Text(value = value)
    FfiInlineKind.SoftBreak -> MarkdownInlineKind.SoftBreak
    FfiInlineKind.HardBreak -> MarkdownInlineKind.HardBreak
    is FfiInlineKind.Code -> MarkdownInlineKind.Code(value = value)
    is FfiInlineKind.Math -> MarkdownInlineKind.Math(latex = latex)
    is FfiInlineKind.Image -> MarkdownInlineKind.Image(alt = alt, url = url)
    is FfiInlineKind.FootnoteRef -> MarkdownInlineKind.FootnoteRef(label = label)
}

private fun FfiAlertKind.toIr(): MarkdownAlertKind = when (this) {
    FfiAlertKind.NOTE -> MarkdownAlertKind.Note
    FfiAlertKind.TIP -> MarkdownAlertKind.Tip
    FfiAlertKind.IMPORTANT -> MarkdownAlertKind.Important
    FfiAlertKind.WARNING -> MarkdownAlertKind.Warning
    FfiAlertKind.CAUTION -> MarkdownAlertKind.Caution
}

private fun FfiTableAlignment.toIr(): MarkdownTableAlignment = when (this) {
    FfiTableAlignment.NONE -> MarkdownTableAlignment.None
    FfiTableAlignment.LEFT -> MarkdownTableAlignment.Left
    FfiTableAlignment.CENTER -> MarkdownTableAlignment.Center
    FfiTableAlignment.RIGHT -> MarkdownTableAlignment.Right
}

private fun FfiHighlightSpan.toIr(): MarkdownHighlightSpan = MarkdownHighlightSpan(
    start = start.toInt(),
    end = end.toInt(),
    kind = kind.toIr(),
)

private fun FfiHighlightKind.toIr(): MarkdownHighlightKind = when (this) {
    FfiHighlightKind.KEYWORD -> MarkdownHighlightKind.Keyword
    FfiHighlightKind.TYPE -> MarkdownHighlightKind.Type
    FfiHighlightKind.FUNCTION -> MarkdownHighlightKind.Function
    FfiHighlightKind.METHOD -> MarkdownHighlightKind.Method
    FfiHighlightKind.PROPERTY -> MarkdownHighlightKind.Property
    FfiHighlightKind.VARIABLE -> MarkdownHighlightKind.Variable
    FfiHighlightKind.PARAMETER -> MarkdownHighlightKind.Parameter
    FfiHighlightKind.STRING -> MarkdownHighlightKind.String
    FfiHighlightKind.ESCAPE -> MarkdownHighlightKind.Escape
    FfiHighlightKind.NUMBER -> MarkdownHighlightKind.Number
    FfiHighlightKind.CONSTANT -> MarkdownHighlightKind.Constant
    FfiHighlightKind.COMMENT -> MarkdownHighlightKind.Comment
    FfiHighlightKind.OPERATOR -> MarkdownHighlightKind.Operator
    FfiHighlightKind.PUNCTUATION -> MarkdownHighlightKind.Punctuation
    FfiHighlightKind.ATTRIBUTE -> MarkdownHighlightKind.Attribute
    FfiHighlightKind.TAG -> MarkdownHighlightKind.Tag
    FfiHighlightKind.DIFF_ADD -> MarkdownHighlightKind.DiffAdd
    FfiHighlightKind.DIFF_DELETE -> MarkdownHighlightKind.DiffDelete
    FfiHighlightKind.DIFF_HUNK -> MarkdownHighlightKind.DiffHunk
}
