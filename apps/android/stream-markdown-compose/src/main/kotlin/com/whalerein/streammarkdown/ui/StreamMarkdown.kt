package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import com.whalerein.streammarkdown.model.CachingMarkdownParser
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownParseOptions
import com.whalerein.streammarkdown.theme.LocalMarkdownParser
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownConfig
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownCopy
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme

/**
 * Renders raw Markdown text through the host parser.
 *
 * ```kotlin
 * StreamMarkdown(text = messageBody)
 * StreamMarkdown(text = streamingText, isStreaming = isGenerating)
 * ```
 *
 * Parsing runs on [Dispatchers.Default], never in composition: a host parser may
 * be expensive (WhaleRein's Rust engine builds its highlight registry on first
 * use), so the main thread only ever renders an already-parsed document. The last
 * successful document stays on screen while the next parse is in flight; the
 * final document for `isStreaming == false` appears as soon as its parse completes.
 * While [isStreaming] is true, text changes are coalesced to roughly 30 Hz, so a
 * fast token stream cannot force one parse and one redraw per token.
 *
 * When no parser is reachable (`config.parser`, then [LocalMarkdownParser], then
 * nothing) the raw text is rendered as selectable body text instead of crashing.
 *
 * Use the [MarkdownDocument] overload when the host already parsed the document.
 */
@Composable
fun StreamMarkdown(
    text: String,
    isStreaming: Boolean = false,
    theme: StreamMarkdownTheme = StreamMarkdownTheme.fromMaterial3(MaterialTheme.colorScheme),
    config: StreamMarkdownConfig = StreamMarkdownConfig(),
    modifier: Modifier = Modifier,
) {
    val parser = config.parser ?: LocalMarkdownParser.current
    if (parser == null) {
        RawMarkdownText(text = text, theme = theme, modifier = modifier)
        return
    }
    val displayedText = rememberStreamingText(
        text = text,
        isStreaming = isStreaming,
        frameIntervalMillis = config.streamingFrameIntervalMillis,
    )
    val options = remember(isStreaming) { MarkdownParseOptions(streaming = isStreaming) }
    val document = rememberParsedDocument(parser = parser, text = displayedText, options = options)
        ?: return
    StreamMarkdown(
        document = document,
        isStreaming = isStreaming,
        theme = theme,
        config = config,
        modifier = modifier,
    )
}

/**
 * Parses [text] on a background dispatcher and keeps the previous document until a
 * new parse succeeds. Returns null until the first successful parse; parse failures
 * leave the previous document (or the raw-text fallback) in place, so a malformed
 * host parser can never crash the conversation.
 */
@Composable
private fun rememberParsedDocument(
    parser: com.whalerein.streammarkdown.model.MarkdownParser,
    text: String,
    options: MarkdownParseOptions,
): MarkdownDocument? {
    val cachingParser = parser as? CachingMarkdownParser
    val immediate = remember(parser, text, options) {
        if (options.streaming || cachingParser == null) {
            null
        } else {
            cachingParser.cached(text, options)
                ?: if (cachingParser.isReadyForSyncParse && text.length <= SYNC_PARSE_MAX_CHARS) {
                    runCatching { cachingParser.parse(text, options) }.getOrNull()
                } else {
                    null
                }
        }
    }
    var document by remember(parser) { mutableStateOf(immediate) }
    LaunchedEffect(parser, text, options) {
        if (immediate != null) {
            document = immediate
            return@LaunchedEffect
        }
        val parsed = withContext(Dispatchers.Default) {
            runCatching { parser.parse(text, options) }.getOrNull()
        }
        if (parsed != null) document = parsed
    }
    return immediate ?: document
}

/**
 * Renders a pre-parsed document, for hosts that parse off the main thread or
 * reuse a document across recompositions.
 */
@Composable
fun StreamMarkdown(
    document: MarkdownDocument,
    isStreaming: Boolean = false,
    theme: StreamMarkdownTheme = StreamMarkdownTheme.fromMaterial3(MaterialTheme.colorScheme),
    config: StreamMarkdownConfig = StreamMarkdownConfig(),
    modifier: Modifier = Modifier,
) {
    val copy = config.copy
    CompositionLocalProvider(
        LocalStreamMarkdownTheme provides theme,
        LocalStreamMarkdownConfig provides config,
        LocalStreamMarkdownCopy provides copy,
    ) {
        val resolver = remember(document, config.maxArenaDepth) {
            ArenaResolver(document, config.maxArenaDepth)
        }
        val roots = remember(resolver) { resolver.roots() }
        Column(
            modifier = modifier.fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(BLOCK_SPACING),
        ) {
            roots.forEach { node ->
                key(node.block.stableId) {
                    RenderBlockNode(node)
                }
            }
        }
    }
}

/** Renders one resolved arena node, dispatching on its block kind. */
@Composable
internal fun RenderBlockNode(node: ResolvedBlockNode) {
    when (val kind = node.block.kind) {
        is MarkdownBlockKind.Paragraph -> ParagraphBlock(kind)
        is MarkdownBlockKind.Heading -> HeadingBlock(kind)
        is MarkdownBlockKind.ListBlock -> ListBlockView(node, kind)
        is MarkdownBlockKind.Quote -> QuoteBlock(node, kind)
        MarkdownBlockKind.Rule -> RuleBlock()
        is MarkdownBlockKind.Code -> CodeBlock(
            language = kind.language,
            content = kind.content,
            spans = kind.spans,
            isClosed = kind.isClosed,
        )

        is MarkdownBlockKind.Table -> MarkdownTable(
            alignments = kind.alignments,
            headers = kind.headers,
            rows = kind.rows,
        )

        is MarkdownBlockKind.MathBlock -> MathBlock(latex = kind.latex, isClosed = kind.isClosed)
        is MarkdownBlockKind.Details -> DetailsBlock(node, kind)
        is MarkdownBlockKind.FootnoteDefinition -> FootnoteBlock(node, kind)
    }
}

/**
 * Coalesces streaming text at [frameIntervalMillis] (33 ms by default).
 *
 * Uses [snapshotFlow] so the coroutine suspends with zero VSync wakeups when
 * the token stream pauses, and sleeps only the remaining coalescing window when
 * tokens arrive faster than [frameIntervalMillis]. When streaming ends the
 * caller uses the raw parameter directly, so the final document is exact.
 */
@Composable
private fun rememberStreamingText(
    text: String,
    isStreaming: Boolean,
    frameIntervalMillis: Long,
): String {
    if (!isStreaming) return text
    val latestText by rememberUpdatedState(text)
    var displayedText by remember { mutableStateOf(text) }
    val coalescer = remember(frameIntervalMillis) {
        StreamingCoalescer(frameIntervalMillis * 1_000_000L)
    }
    LaunchedEffect(coalescer, isStreaming) {
        coalescer.reset()
        snapshotFlow { latestText }.collect { incoming ->
            if (incoming == displayedText) return@collect
            val waitNanos = coalescer.delayUntilNextFrameNanos(System.nanoTime())
            if (waitNanos > 0L) {
                delay((waitNanos + 999_999L) / 1_000_000L)
            }
            coalescer.markFrameRendered(System.nanoTime())
            displayedText = latestText
        }
    }
    return displayedText
}

/** Zero-parser fallback: raw text as selectable body text, never a crash. */
@Composable
private fun RawMarkdownText(
    text: String,
    theme: StreamMarkdownTheme,
    modifier: Modifier = Modifier,
) {
    SelectionContainer(modifier = modifier.fillMaxWidth()) {
        Text(text = text, style = theme.bodyTextStyle)
    }
}

private val BLOCK_SPACING = 12.dp
private const val SYNC_PARSE_MAX_CHARS = 8_192
