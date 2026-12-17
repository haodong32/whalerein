package com.whalerein.streammarkdown.ui

import android.graphics.Paint
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.text.InlineTextContent
import androidx.compose.foundation.text.appendInlineContent
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import kotlin.math.roundToInt
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.LinkInteractionListener
import androidx.compose.ui.text.Placeholder
import androidx.compose.ui.text.PlaceholderVerticalAlign
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.BaselineShift
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.isSpecified
import com.whalerein.streammarkdown.math.MathFallbackPolicy
import com.whalerein.streammarkdown.math.MathRenderRequest
import com.whalerein.streammarkdown.math.MathRenderResult
import com.whalerein.streammarkdown.model.MarkdownInlineKind
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownConfig
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme

/** An inline formula that must be drawn through `Text(inlineContent = ...)`. */
@Immutable
data class InlineMathPlaceholder(val id: String, val latex: String)

/** Pure result of flattening the inline span list into a Compose text payload. */
@Immutable
data class InlineTextModel(
    val annotated: AnnotatedString,
    val mathPlaceholders: List<InlineMathPlaceholder>,
) {
    /** True when the text contains an inline formula placeholder. */
    val hasInlineMath: Boolean get() = mathPlaceholders.isNotEmpty()
}

/**
 * Flattens the core's flat inline spans into an [AnnotatedString].
 *
 * This is deliberately pure (no composition) so unit tests can assert the exact
 * UTF-16 output, the placeholder positions and the link policy without a device.
 * Inline math becomes an `appendInlineContent` placeholder; the composable layer
 * fills it with a rendered formula or the raw LaTeX text.
 */
object InlineTextModelBuilder {
    fun build(
        spans: List<MarkdownInlineSpan>,
        theme: StreamMarkdownTheme,
        config: StreamMarkdownConfig,
        placeholderPrefix: String = "math",
    ): InlineTextModel = buildInternal(
        spans = spans,
        theme = theme,
        config = config,
        placeholderPrefix = placeholderPrefix,
        renderMathAsPlaceholder = true,
    )

    /**
     * Variant used at render time when no [com.whalerein.streammarkdown.math.MathRenderer]
     * is installed: inline math is appended directly as styled monospace text so
     * it wraps naturally and is never clipped by a fixed-width placeholder.
     */
    internal fun buildWithoutMathPlaceholders(
        spans: List<MarkdownInlineSpan>,
        theme: StreamMarkdownTheme,
        config: StreamMarkdownConfig,
    ): InlineTextModel = buildInternal(
        spans = spans,
        theme = theme,
        config = config,
        placeholderPrefix = "math",
        renderMathAsPlaceholder = false,
    )

    private fun buildInternal(
        spans: List<MarkdownInlineSpan>,
        theme: StreamMarkdownTheme,
        config: StreamMarkdownConfig,
        placeholderPrefix: String,
        renderMathAsPlaceholder: Boolean,
    ): InlineTextModel {
        val placeholders = ArrayList<InlineMathPlaceholder>()
        val annotated = buildAnnotatedString {
            spans.forEachIndexed { index, span ->
                when (val kind = span.kind) {
                    is MarkdownInlineKind.Text -> appendStyled(
                        span,
                        kind.value,
                        theme,
                        onOpenLink = config.onOpenLink,
                    )

                    MarkdownInlineKind.SoftBreak -> appendStyled(span, " ", theme)
                    MarkdownInlineKind.HardBreak -> appendStyled(span, "\n", theme)
                    is MarkdownInlineKind.Code -> appendStyled(
                        span,
                        kind.value,
                        theme,
                        inlineCode = true,
                        onOpenLink = config.onOpenLink,
                    )

                    is MarkdownInlineKind.Math -> if (renderMathAsPlaceholder) {
                        val placeholderId = "$placeholderPrefix:$index"
                        placeholders.add(InlineMathPlaceholder(placeholderId, kind.latex))
                        appendInlineContent(placeholderId, kind.latex)
                    } else {
                        appendStyled(
                            span,
                            kind.latex,
                            theme,
                            inlineCode = true,
                            onOpenLink = config.onOpenLink,
                        )
                    }

                    is MarkdownInlineKind.Image -> {
                        // Remote images never load: the alt text is the whole image.
                        val label = kind.alt.ifBlank { config.copy.imageAltFallback }
                        appendStyled(span, label, theme, imageAlt = true)
                    }

                    is MarkdownInlineKind.FootnoteRef -> appendStyled(
                        span,
                        "[${kind.label}]",
                        theme,
                        footnote = true,
                        onOpenLink = config.onOpenLink,
                    )
                }
            }
        }
        return InlineTextModel(annotated, placeholders)
    }

    private fun AnnotatedString.Builder.appendStyled(
        span: MarkdownInlineSpan,
        value: String,
        theme: StreamMarkdownTheme,
        inlineCode: Boolean = false,
        imageAlt: Boolean = false,
        footnote: Boolean = false,
        onOpenLink: ((url: String) -> Unit)? = null,
    ) {
        if (value.isEmpty()) return
        val style = spanStyle(span, theme, inlineCode, imageAlt, footnote)
        val link = span.link
        val start = length
        withStyle(style) { append(value) }
        if (link != null && link.allowed && onOpenLink != null) {
            // Link opening is host-owned: the module never opens an external app
            // by itself. Without onOpenLink the allowed text is not clickable.
            val targetUrl = link.url
            addLink(
                LinkAnnotation.Url(
                    url = targetUrl,
                    styles = theme.linkTextStyles,
                    linkInteractionListener = object : LinkInteractionListener {
                        override fun onClick(link: LinkAnnotation) {
                            onOpenLink(targetUrl)
                        }
                    },
                ),
                start,
                length,
            )
        }
    }

    private fun spanStyle(
        span: MarkdownInlineSpan,
        theme: StreamMarkdownTheme,
        inlineCode: Boolean,
        imageAlt: Boolean,
        footnote: Boolean,
    ): SpanStyle {
        var style = SpanStyle()
        if (span.style.bold) style = style.copy(fontWeight = FontWeight.Bold)
        if (span.style.italic) style = style.copy(fontStyle = FontStyle.Italic)
        if (span.style.strikethrough) style = style.copy(textDecoration = TextDecoration.LineThrough)
        if (inlineCode) {
            style = style.copy(
                fontFamily = FontFamily.Monospace,
                background = theme.inlineCodeBackground,
                color = theme.colorScheme.onSurface,
            )
        }
        if (imageAlt) {
            style = style.copy(fontStyle = FontStyle.Italic, color = theme.colorScheme.onSurfaceVariant)
        }
        if (footnote) {
            style = style.copy(
                fontSize = 0.8.em,
                baselineShift = BaselineShift(0.4f),
                color = theme.linkColor,
            )
        }
        return style
    }
}

/**
 * Renders flat inline spans with bold/italic/strike, inline code backgrounds,
 * links, footnote refs, image alt text and inline formulas.
 *
 * Inline formulas are drawn through `InlineTextContent`, so a host that provides
 * no [com.whalerein.streammarkdown.math.MathRenderer] still sees readable raw
 * LaTeX text.
 */
@Composable
fun InlineText(
    spans: List<MarkdownInlineSpan>,
    style: TextStyle,
    modifier: Modifier = Modifier,
    textAlign: TextAlign? = null,
    maxLines: Int = Int.MAX_VALUE,
    overflow: TextOverflow = TextOverflow.Clip,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current) {
        "InlineText must be used inside StreamMarkdown"
    }
    val config = LocalStreamMarkdownConfig.current
    val model = remember(spans, theme, config) {
        if (config.mathRenderer == null) {
            InlineTextModelBuilder.buildWithoutMathPlaceholders(spans, theme, config)
        } else {
            InlineTextModelBuilder.build(spans, theme, config)
        }
    }
    if (!model.hasInlineMath) {
        Text(
            text = model.annotated,
            style = style,
            modifier = modifier,
            textAlign = textAlign,
            maxLines = maxLines,
            overflow = overflow,
        )
        return
    }
    val inlineContents = model.mathPlaceholders.associate { placeholder ->
        placeholder.id to RememberInlineMathContent(placeholder, style)
    }
    Text(
        text = model.annotated,
        style = style,
        modifier = modifier,
        textAlign = textAlign,
        maxLines = maxLines,
        overflow = overflow,
        inlineContent = inlineContents,
    )
}

/** Builds the inline-content slot for one formula placeholder. */
@Composable
private fun RememberInlineMathContent(
    placeholder: InlineMathPlaceholder,
    style: TextStyle,
): InlineTextContent {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val config = LocalStreamMarkdownConfig.current
    val density = LocalDensity.current
    val fontSize = if (style.fontSize.isSpecified) style.fontSize else theme.mathTextStyle.fontSize
    val request = with(density) {
        MathRenderRequest(
            fontSizePx = fontSize.toPx(),
            fontScale = density.fontScale,
            color = if (style.color != androidx.compose.ui.graphics.Color.Unspecified) {
                style.color
            } else {
                theme.colorScheme.onSurface
            },
            inline = true,
        )
    }
    val renderer = config.mathRenderer
    val result = remember(placeholder.latex, request, renderer) {
        renderer?.render(placeholder.latex, request)
    }
    val bitmapResult = (result as? MathRenderResult.Bitmap)
        ?.takeIf { MathFallbackPolicy.isUsable(it) }
    if (bitmapResult == null) {
        val fallbackText = placeholder.latex
        val widthEm = (fallbackText.length.coerceAtLeast(1) * 0.72f + 0.4f).em
        return InlineTextContent(
            Placeholder(
                width = widthEm,
                height = 1.3.em,
                placeholderVerticalAlign = PlaceholderVerticalAlign.TextBottom,
            ),
        ) {
            Text(
                text = fallbackText,
                style = theme.mathTextStyle.copy(fontSize = fontSize),
                maxLines = 1,
            )
        }
    }
    val bitmapWidthPx = bitmapResult.image.width.toFloat()
    val bitmapHeightPx = bitmapResult.image.height.toFloat()
    val centerAboveBaselinePx = remember(request.fontSizePx) {
        val fm = Paint().apply { textSize = request.fontSizePx }.fontMetrics
        -(fm.ascent + fm.descent) / 2f
    }
    val placement = remember(bitmapHeightPx, bitmapResult.baselineFraction, centerAboveBaselinePx) {
        computeInlineMathPlacement(
            bitmapHeightPx = bitmapHeightPx,
            baselineFraction = bitmapResult.baselineFraction,
            textCenterAboveBaselinePx = centerAboveBaselinePx,
        )
    }
    val widthDp = with(density) { bitmapWidthPx.toDp() }
    val heightDp = with(density) { bitmapHeightPx.toDp() }
    val boxHeightDp = with(density) { placement.boxHeightPx.toDp() }
    val topOffsetPx = placement.topOffsetPx.roundToInt()
    return InlineTextContent(
        Placeholder(
            width = with(density) { widthDp.toSp() },
            height = with(density) { boxHeightDp.toSp() },
            placeholderVerticalAlign = PlaceholderVerticalAlign.TextCenter,
        ),
    ) {
        Box(modifier = Modifier.fillMaxSize()) {
            Image(
                bitmap = bitmapResult.image,
                contentDescription = placeholder.latex,
                contentScale = ContentScale.Fit,
                modifier = Modifier
                    .offset { IntOffset(0, topOffsetPx) }
                    .size(widthDp, heightDp)
                    .semantics { contentDescription = placeholder.latex },
            )
        }
    }
}

/**
 * Pure geometry for aligning an inline math bitmap's typographic baseline to
 * the surrounding text's alphabetic baseline inside Compose's
 * [PlaceholderVerticalAlign.TextCenter] slot.
 *
 * Compose's `TextCenter` places the placeholder's vertical center at
 * `baseline - textCenterAboveBaselinePx` and expands both ascent and descent
 * symmetrically so tall formulas never clip or collide with adjacent lines.
 */
internal data class InlineMathPlacement(
    val boxHeightPx: Float,
    val topOffsetPx: Float,
)

internal fun computeInlineMathPlacement(
    bitmapHeightPx: Float,
    baselineFraction: Float,
    textCenterAboveBaselinePx: Float,
): InlineMathPlacement {
    val clampedFraction = baselineFraction.coerceIn(0.05f, 1.0f)
    val formulaAscentPx = bitmapHeightPx * clampedFraction
    val formulaDescentPx = bitmapHeightPx * (1f - clampedFraction)
    val upFromCenterPx = (formulaAscentPx - textCenterAboveBaselinePx).coerceAtLeast(0f)
    val downFromCenterPx = (formulaDescentPx + textCenterAboveBaselinePx).coerceAtLeast(0f)
    val halfHeightPx = maxOf(upFromCenterPx, downFromCenterPx, bitmapHeightPx / 2f)
    val boxHeightPx = halfHeightPx * 2f
    val maxTopOffset = (boxHeightPx - bitmapHeightPx).coerceAtLeast(0f)
    val topOffsetPx = (halfHeightPx + textCenterAboveBaselinePx - formulaAscentPx)
        .coerceIn(0f, maxTopOffset)
    return InlineMathPlacement(
        boxHeightPx = boxHeightPx,
        topOffsetPx = topOffsetPx,
    )
}

/**
 * Plain body text with free selection when the host allows it.
 *
 * Paragraphs that contain inline formulas are **not** wrapped in
 * `SelectionContainer`: Compose does not support text selection across
 * `InlineTextContent`, which is the crash the acceptance criteria forbid. Those
 * paragraphs stay copyable through the platform's normal text tools.
 */
@Composable
internal fun SelectableInlineText(
    spans: List<MarkdownInlineSpan>,
    style: TextStyle,
    modifier: Modifier = Modifier,
    textAlign: TextAlign? = null,
) {
    val config = LocalStreamMarkdownConfig.current
    val containsMathPlaceholder = config.mathRenderer != null && spans.any { it.kind is MarkdownInlineKind.Math }
    if (config.selectableText && !containsMathPlaceholder) {
        SelectionContainer(modifier = modifier) {
            InlineText(spans = spans, style = style, textAlign = textAlign)
        }
    } else {
        InlineText(spans = spans, style = style, modifier = modifier, textAlign = textAlign)
    }
}
