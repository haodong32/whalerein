package com.whalerein.streammarkdown.model

import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.ui.text.font.FontWeight
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownCopy
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme
import com.whalerein.streammarkdown.ui.InlineTextModelBuilder
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/**
 * Platform-neutral IR mirror, inline builder and theme/config defaults.
 *
 * These run on a plain JVM: the host can implement and verify the renderer before
 * any Rust binding exists, and the app adapter can map the UniFFI records into
 * these types.
 */
class StreamMarkdownModelTest {

    private val theme = StreamMarkdownTheme.fromPalette(lightColorScheme(), dark = false)
    private val config = StreamMarkdownConfig()

    @Test
    fun `parse options defaults mirror the frozen Rust options`() {
        val options = MarkdownParseOptions()
        assertFalse(options.streaming)
        assertTrue(options.enableMath)
        assertTrue(options.enableTables)
        assertTrue(options.enableTasklists)
        assertTrue(options.enableAlerts)
        assertTrue(options.enableDetails)
        assertTrue(options.enableHighlight)
        assertNull(options.enabledLanguages)
        assertEquals(listOf("http", "https", "mailto"), options.allowedLinkSchemes)
        assertEquals(16, options.maxNestingDepth)
        assertEquals(32_768, options.maxHighlightBytes)
        assertEquals(options, MarkdownParseOptions.Default)
    }

    @Test
    fun `empty document is a safe default`() {
        assertTrue(MarkdownDocument.Empty.blocks.isEmpty())
        assertTrue(MarkdownDocument.Empty.rootIds.isEmpty())
    }

    @Test
    fun `block kinds keep the arena contract`() {
        val paragraph = MarkdownBlockKind.Paragraph(
            inlines = listOf(MarkdownInlineSpan(MarkdownInlineKind.Text("hello"))),
        )
        val quote = MarkdownBlockKind.Quote(alert = MarkdownAlertKind.Warning, childBlockIds = listOf(1, 2))
        val code = MarkdownBlockKind.Code(
            language = "kotlin",
            content = "val x = 1",
            spans = listOf(MarkdownHighlightSpan(0, 3, MarkdownHighlightKind.Keyword)),
            isClosed = false,
        )
        val blocks = listOf(
            MarkdownBlock(1uL, paragraph),
            MarkdownBlock(2uL, quote),
            MarkdownBlock(3uL, code),
        )
        val document = MarkdownDocument(blocks = blocks, rootIds = listOf(0, 1, 2))
        assertEquals(listOf(1uL, 2uL, 3uL), document.blocks.map { it.stableId })
        assertEquals(3, document.rootIds.size)
        assertEquals("kotlin", (blocks[2].kind as MarkdownBlockKind.Code).language)
    }

    @Test
    fun `inline model formats styles and placeholder math`() {
        val spans = listOf(
            MarkdownInlineSpan(MarkdownInlineKind.Text("plain ")),
            MarkdownInlineSpan(
                MarkdownInlineKind.Text("bold"),
                style = MarkdownInlineStyle(bold = true),
            ),
            MarkdownInlineSpan(MarkdownInlineKind.Text(" and ")),
            MarkdownInlineSpan(
                MarkdownInlineKind.Math("x^2"),
                style = MarkdownInlineStyle(italic = true),
            ),
        )
        val model = InlineTextModelBuilder.build(spans, theme, config)
        assertTrue(model.hasInlineMath)
        assertEquals(1, model.mathPlaceholders.size)
        assertEquals("x^2", model.mathPlaceholders.single().latex)
        // Compose 1.13 inline content keeps the alternate (raw LaTeX) text in the
        // AnnotatedString and replaces the annotated range at draw time.
        assertEquals("plain bold and x^2", model.annotated.text)
        assertTrue(model.annotated.spanStyles.any { it.item.fontWeight == FontWeight.Bold })
    }

    @Test
    fun `inline code gets a background and is not a placeholder`() {
        val spans = listOf(
            MarkdownInlineSpan(MarkdownInlineKind.Text("run ")),
            MarkdownInlineSpan(MarkdownInlineKind.Code("make test")),
        )
        val model = InlineTextModelBuilder.build(spans, theme, config)
        assertEquals("run make test", model.annotated.text)
        assertFalse(model.hasInlineMath)
        assertTrue(model.annotated.spanStyles.any { it.item.background != androidx.compose.ui.graphics.Color.Unspecified })
    }

    @Test
    fun `links only become annotations when the core allows them`() {
        val allowed = listOf(
            MarkdownInlineSpan(
                MarkdownInlineKind.Text("docs"),
                link = MarkdownInlineLink("https://example.test/docs", allowed = true),
            ),
        )
        val denied = listOf(
            MarkdownInlineSpan(
                MarkdownInlineKind.Text("run"),
                link = MarkdownInlineLink("javascript:alert(1)", allowed = false),
            ),
        )
        // The host opts into clickable links by providing onOpenLink; without it an
        // allowed link is styled but not interactive.
        val linkConfig = config.copy(onOpenLink = {})
        val allowedModel = InlineTextModelBuilder.build(allowed, theme, linkConfig)
        val unclickableModel = InlineTextModelBuilder.build(allowed, theme, config)
        val deniedModel = InlineTextModelBuilder.build(denied, theme, linkConfig)
        assertEquals("docs", allowedModel.annotated.text)
        assertEquals("run", deniedModel.annotated.text)
        // Only the allowed text carries a link annotation; the denied one is
        // plain text so nothing can be opened accidentally.
        assertTrue(allowedModel.annotated.getLinkAnnotations(0, 4).isNotEmpty())
        assertTrue(unclickableModel.annotated.getLinkAnnotations(0, 4).isEmpty())
        assertTrue(deniedModel.annotated.getLinkAnnotations(0, 3).isEmpty())
    }

    @Test
    fun `image renders alt text and never loads the remote url`() {
        val spans = listOf(
            MarkdownInlineSpan(MarkdownInlineKind.Image(alt = "diagram", url = "https://example.test/a.png")),
        )
        val model = InlineTextModelBuilder.build(spans, theme, config)
        assertEquals("diagram", model.annotated.text)
        assertFalse(model.annotated.text.contains("https://"))
    }

    @Test
    fun `image without alt falls back to localized copy`() {
        val spans = listOf(MarkdownInlineSpan(MarkdownInlineKind.Image(alt = "", url = "https://example.test/a.png")))
        val model = InlineTextModelBuilder.build(spans, theme, config)
        assertEquals(StreamMarkdownCopy().imageAltFallback, model.annotated.text)
    }

    @Test
    fun `footnote reference and hard break flatten to text`() {
        val spans = listOf(
            MarkdownInlineSpan(MarkdownInlineKind.Text("line")),
            MarkdownInlineKind.HardBreak.let { MarkdownInlineSpan(it) },
            MarkdownInlineSpan(MarkdownInlineKind.FootnoteRef("note")),
        )
        val model = InlineTextModelBuilder.build(spans, theme, config)
        assertEquals("line\n[note]", model.annotated.text)
    }

    @Test
    fun `config defaults follow the product contract`() {
        assertEquals(25, StreamMarkdownConfig.DEFAULT_CODE_FOLD_LINES)
        assertEquals(30, StreamMarkdownConfig.DEFAULT_TABLE_FOLD_ROWS)
        assertEquals(33L, StreamMarkdownConfig.DEFAULT_STREAMING_FRAME_MILLIS)
        assertTrue(StreamMarkdownConfig().showLineNumbers)
        assertTrue(StreamMarkdownConfig().selectableText)
        assertEquals(StreamMarkdownCopy(), StreamMarkdownConfig().copy)
        assertNull(StreamMarkdownConfig().parser)
        assertNull(StreamMarkdownConfig().mathRenderer)
    }

    @Test
    fun `theme exposes 19 syntax slots and material alert colors`() {
        assertEquals(19, MarkdownHighlightKind.entries.size)
        assertEquals(theme.syntax.keyword, theme.syntax.colorFor(MarkdownHighlightKind.Keyword))
        assertEquals(theme.syntax.diffHunk, theme.syntax.colorFor(MarkdownHighlightKind.DiffHunk))
        val dark = StreamMarkdownTheme.fromPalette(darkColorScheme(), dark = true)
        assertEquals(com.whalerein.streammarkdown.theme.SyntaxColorScheme.Dark, dark.syntax)
        assertEquals(com.whalerein.streammarkdown.theme.SyntaxColorScheme.Light, theme.syntax)
        val alertColors = MarkdownAlertKind.entries.map { theme.alertColor(it) }.toSet()
        assertEquals(5, alertColors.size)
        assertTrue(theme.alertColor(MarkdownAlertKind.Note) != dark.alertColor(MarkdownAlertKind.Note))
        assertNotNull(theme.headingStyle(1))
        assertEquals(6, theme.headingStyles.size)
    }

    @Test
    fun `heading level is clamped into the type scale`() {
        assertEquals(theme.headingStyles.first(), theme.headingStyle(0))
        assertEquals(theme.headingStyles.last(), theme.headingStyle(9))
    }
}
