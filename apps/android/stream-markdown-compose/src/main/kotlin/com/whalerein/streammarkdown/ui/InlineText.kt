package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.Image
import androidx.compose.foundation.text.InlineTextContent
import androidx.compose.foundation.text.appendInlineContent
import androidx.compose.foundation.layout.size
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

                    is MarkdownInlineKind.Math -> {
                        val placeholderId = "$placeholderPrefix:$index"
                        placeholders.add(InlineMathPlaceholder(placeholderId, kind.latex))
                        appendInlineContent(placeholderId, kind.latex)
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
    val model = remember(spans, theme, config) { InlineTextModelBuilder.build(spans, theme, config) }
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
            inline = true,
        )
    }
    val renderer = config.mathRenderer
    val result = remember(placeholder.latex, request, renderer) {
        if (renderer == null) null else renderer.render(placeholder.latex, request)
    }
    val bitmapResult = (result as? MathRenderResult.Bitmap)
        ?.takeIf { MathFallbackPolicy.isUsable(it) }
    if (bitmapResult == null) {
        val fallbackText = placeholder.latex
        val widthEm = (fallbackText.length.coerceAtLeast(1) * 0.55f).em
        return InlineTextContent(
            Placeholder(
                width = widthEm,
                height = 1.2.em,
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
    val widthDp = with(density) { bitmapResult.image.width.toDp() }
    val heightDp = with(density) { bitmapResult.image.height.toDp() }
    return InlineTextContent(
        Placeholder(
            width = with(density) { widthDp.toSp() },
            height = with(density) { heightDp.toSp() },
            placeholderVerticalAlign = PlaceholderVerticalAlign.TextBottom,
        ),
    ) {
        Image(
            bitmap = bitmapResult.image,
            contentDescription = placeholder.latex,
            contentScale = ContentScale.Fit,
            modifier = Modifier
                .size(widthDp, heightDp)
                .semantics { contentDescription = placeholder.latex },
        )
    }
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
    val containsMath = spans.any { it.kind is MarkdownInlineKind.Math }
    if (config.selectableText && !containsMath) {
        SelectionContainer(modifier = modifier) {
            InlineText(spans = spans, style = style, textAlign = textAlign)
        }
    } else {
        InlineText(spans = spans, style = style, modifier = modifier, textAlign = textAlign)
    }
}
