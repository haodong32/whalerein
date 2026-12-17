package com.whalerein.streammarkdown.theme

import androidx.compose.runtime.Immutable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.runtime.Composable
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import com.whalerein.streammarkdown.model.MarkdownAlertKind
import com.whalerein.streammarkdown.model.MarkdownHighlightKind

/**
 * The 19 syntax highlight slots emitted by the core highlighter.
 *
 * The renderer maps every [MarkdownHighlightKind] to exactly one slot, so a host
 * can fully re-theme code blocks without touching the module.
 */
@Immutable
data class SyntaxColorScheme(
    val keyword: Color,
    val type: Color,
    val function: Color,
    val method: Color,
    val property: Color,
    val variable: Color,
    val parameter: Color,
    val string: Color,
    val escape: Color,
    val number: Color,
    val constant: Color,
    val comment: Color,
    val operator: Color,
    val punctuation: Color,
    val attribute: Color,
    val tag: Color,
    val diffAdd: Color,
    val diffDelete: Color,
    val diffHunk: Color,
) {
    fun colorFor(kind: MarkdownHighlightKind): Color = when (kind) {
        MarkdownHighlightKind.Keyword -> keyword
        MarkdownHighlightKind.Type -> type
        MarkdownHighlightKind.Function -> function
        MarkdownHighlightKind.Method -> method
        MarkdownHighlightKind.Property -> property
        MarkdownHighlightKind.Variable -> variable
        MarkdownHighlightKind.Parameter -> parameter
        MarkdownHighlightKind.String -> string
        MarkdownHighlightKind.Escape -> escape
        MarkdownHighlightKind.Number -> number
        MarkdownHighlightKind.Constant -> constant
        MarkdownHighlightKind.Comment -> comment
        MarkdownHighlightKind.Operator -> operator
        MarkdownHighlightKind.Punctuation -> punctuation
        MarkdownHighlightKind.Attribute -> attribute
        MarkdownHighlightKind.Tag -> tag
        MarkdownHighlightKind.DiffAdd -> diffAdd
        MarkdownHighlightKind.DiffDelete -> diffDelete
        MarkdownHighlightKind.DiffHunk -> diffHunk
    }

    companion object {
        /** Refined modern light syntax palette (balanced violet/teal/emerald). */
        @JvmField
        val Light: SyntaxColorScheme = SyntaxColorScheme(
            keyword = Color(0xFF7C3AED),
            type = Color(0xFF0E7490),
            function = Color(0xFF2563EB),
            method = Color(0xFF2563EB),
            property = Color(0xFF0F766E),
            variable = Color(0xFF1F2937),
            parameter = Color(0xFF374151),
            string = Color(0xFF15803D),
            escape = Color(0xFFB45309),
            number = Color(0xFFD97706),
            constant = Color(0xFFB45309),
            comment = Color(0xFF6B7280),
            operator = Color(0xFF64748B),
            punctuation = Color(0xFF64748B),
            attribute = Color(0xFF9333EA),
            tag = Color(0xFF0284C7),
            diffAdd = Color(0xFF15803D),
            diffDelete = Color(0xFFDC2626),
            diffHunk = Color(0xFF0369A1),
        )

        /** Refined modern dark syntax palette (soft, high-legibility tones). */
        @JvmField
        val Dark: SyntaxColorScheme = SyntaxColorScheme(
            keyword = Color(0xFFC084FC),
            type = Color(0xFF67E8F9),
            function = Color(0xFF60A5FA),
            method = Color(0xFF60A5FA),
            property = Color(0xFF5EEAD4),
            variable = Color(0xFFE5E7EB),
            parameter = Color(0xFFD1D5DB),
            string = Color(0xFF86EFAC),
            escape = Color(0xFFFCD34D),
            number = Color(0xFFFBBF24),
            constant = Color(0xFFF59E0B),
            comment = Color(0xFF9CA3AF),
            operator = Color(0xFF94A3B8),
            punctuation = Color(0xFF94A3B8),
            attribute = Color(0xFFD8B4FE),
            tag = Color(0xFF7DD3FC),
            diffAdd = Color(0xFF4ADE80),
            diffDelete = Color(0xFFF87171),
            diffHunk = Color(0xFF38BDF8),
        )
    }
}

/**
 * Visual tokens for the renderer. Everything is derived from the host Material 3
 * [colorScheme] plus the [syntax] palette, so a host theme change re-styles the
 * whole message without any module-level Android theme dependency.
 */
@Immutable
data class StreamMarkdownTheme(
    val colorScheme: ColorScheme,
    val syntax: SyntaxColorScheme,
    val inlineCodeBackground: Color,
    val codeBackground: Color,
    val codeHeaderBackground: Color,
    val tableHeaderBackground: Color,
    val tableBorder: Color,
    val diffAddBackground: Color,
    val diffDeleteBackground: Color,
    val diffHunkBackground: Color,
    val linkColor: Color,
    val quoteBar: Color,
    val bodyTextStyle: TextStyle,
    val codeTextStyle: TextStyle,
    val mathTextStyle: TextStyle,
    val headingStyles: List<TextStyle>,
    val linkTextStyles: TextLinkStyles? = null,
) {
    /** Heading style for a CommonMark level in `1..6`. */
    fun headingStyle(level: Int): TextStyle {
        val index = (level - 1).coerceIn(0, headingStyles.lastIndex)
        return headingStyles[index]
    }

    /** Semantic color for one of the five GitHub alert variants. */
    fun alertColor(kind: MarkdownAlertKind): Color {
        val dark = colorScheme.background.luminance() < 0.5f
        return when (kind) {
            MarkdownAlertKind.Note -> if (dark) Color(0xFF60A5FA) else Color(0xFF2563EB)
            MarkdownAlertKind.Tip -> if (dark) Color(0xFF4ADE80) else Color(0xFF16A34A)
            MarkdownAlertKind.Important -> if (dark) Color(0xFFC084FC) else Color(0xFF7C3AED)
            MarkdownAlertKind.Warning -> if (dark) Color(0xFFFBBF24) else Color(0xFFD97706)
            MarkdownAlertKind.Caution -> if (dark) Color(0xFFF87171) else Color(0xFFDC2626)
        }
    }

    companion object {
        /**
         * Build a theme from the current Material 3 [colorScheme]. This is the
         * default used by [com.whalerein.streammarkdown.ui.StreamMarkdown].
         */
        @Composable
        fun fromMaterial3(colorScheme: ColorScheme = MaterialTheme.colorScheme): StreamMarkdownTheme =
            fromPalette(colorScheme, dark = colorScheme.background.luminance() < 0.5f)

        /**
         * Non-composable factory for tests, previews and host code that already
         * knows the palette. [dark] selects the syntax palette defaults.
         */
        fun fromPalette(
            colorScheme: ColorScheme,
            typography: Typography = Typography(),
            dark: Boolean = colorScheme.background.luminance() < 0.5f,
        ): StreamMarkdownTheme {
            val syntax = if (dark) SyntaxColorScheme.Dark else SyntaxColorScheme.Light
            // Clean neutral-slate surfaces keep code, tables and quotes crisp
            // regardless of the host's dynamic wallpaper tint.
            val codeBackground = if (dark) Color(0xFF161920) else Color(0xFFF8FAFC)
            val codeHeaderBackground = if (dark) Color(0xFF1E222B) else Color(0xFFF1F5F9)
            val inlineCodeBackground = if (dark) Color(0xFF252A34) else Color(0xFFEEF2F6)
            val tableHeaderBackground = if (dark) Color(0xFF1E222B) else Color(0xFFF1F5F9)
            val tableBorder = if (dark) Color(0xFF2D333F) else Color(0xFFE2E8F0)
            val quoteBar = if (dark) Color(0xFF475569) else Color(0xFFCBD5E1)
            val linkStyle = TextLinkStyles(
                style = SpanStyle(color = colorScheme.primary),
            )
            return StreamMarkdownTheme(
                colorScheme = colorScheme,
                syntax = syntax,
                inlineCodeBackground = inlineCodeBackground,
                codeBackground = codeBackground,
                codeHeaderBackground = codeHeaderBackground,
                tableHeaderBackground = tableHeaderBackground,
                tableBorder = tableBorder,
                diffAddBackground = if (dark) Color(0x2E22C55E) else Color(0x1F16A34A),
                diffDeleteBackground = if (dark) Color(0x2EEF4444) else Color(0x1FDC2626),
                diffHunkBackground = if (dark) Color(0x2E38BDF8) else Color(0x1F0284C7),
                linkColor = colorScheme.primary,
                quoteBar = quoteBar,
                bodyTextStyle = typography.bodyLarge,
                codeTextStyle = typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                mathTextStyle = typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                headingStyles = listOf(
                    typography.headlineSmall.copy(fontWeight = FontWeight.Bold),
                    typography.titleLarge.copy(fontWeight = FontWeight.Bold),
                    typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                    typography.labelLarge.copy(fontWeight = FontWeight.SemiBold),
                    typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                ),
                linkTextStyles = linkStyle,
            )
        }

    }
}

/**
 * Provides the active theme to nested renderer components. [StreamMarkdown] sets
 * this; a host custom code-block slot can read it too.
 */
val LocalStreamMarkdownTheme = androidx.compose.runtime.staticCompositionLocalOf<StreamMarkdownTheme?> { null }
