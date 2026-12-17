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
        /** GitHub light palette; used when the Material color scheme is light. */
        @JvmField
        val Light: SyntaxColorScheme = SyntaxColorScheme(
            keyword = Color(0xFFCF222E),
            type = Color(0xFF953800),
            function = Color(0xFF8250DF),
            method = Color(0xFF8250DF),
            property = Color(0xFF0550AE),
            variable = Color(0xFF24292F),
            parameter = Color(0xFF24292F),
            string = Color(0xFF0A3069),
            escape = Color(0xFF116329),
            number = Color(0xFF0550AE),
            constant = Color(0xFF0550AE),
            comment = Color(0xFF6E7781),
            operator = Color(0xFFCF222E),
            punctuation = Color(0xFF24292F),
            attribute = Color(0xFF0550AE),
            tag = Color(0xFF116329),
            diffAdd = Color(0xFF116329),
            diffDelete = Color(0xFFCF222E),
            diffHunk = Color(0xFF0550AE),
        )

        /** One Dark palette; used when the Material color scheme is dark. */
        @JvmField
        val Dark: SyntaxColorScheme = SyntaxColorScheme(
            keyword = Color(0xFFC678DD),
            type = Color(0xFFE5C07B),
            function = Color(0xFF61AFEF),
            method = Color(0xFF61AFEF),
            property = Color(0xFFE06C75),
            variable = Color(0xFFE06C75),
            parameter = Color(0xFFE5C07B),
            string = Color(0xFF98C379),
            escape = Color(0xFF56B6C2),
            number = Color(0xFFD19A66),
            constant = Color(0xFFD19A66),
            comment = Color(0xFF7F848E),
            operator = Color(0xFF56B6C2),
            punctuation = Color(0xFFABB2BF),
            attribute = Color(0xFFD19A66),
            tag = Color(0xFFE06C75),
            diffAdd = Color(0xFF98C379),
            diffDelete = Color(0xFFE06C75),
            diffHunk = Color(0xFF56B6C2),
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
    fun alertColor(kind: MarkdownAlertKind): Color = when (kind) {
        MarkdownAlertKind.Note -> colorScheme.primary
        MarkdownAlertKind.Tip -> colorScheme.tertiary
        MarkdownAlertKind.Important -> colorScheme.secondary
        MarkdownAlertKind.Warning -> colorScheme.error
        MarkdownAlertKind.Caution -> colorScheme.error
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
            val codeBackground = if (dark) {
                colorScheme.surfaceContainerHigh
            } else {
                colorScheme.surfaceContainerLow
            }
            val inlineCodeBackground = if (dark) {
                colorScheme.surfaceContainerHighest
            } else {
                colorScheme.surfaceContainerHigh
            }
            val linkStyle = TextLinkStyles(
                style = SpanStyle(color = colorScheme.primary),
            )
            return StreamMarkdownTheme(
                colorScheme = colorScheme,
                syntax = syntax,
                inlineCodeBackground = inlineCodeBackground,
                codeBackground = codeBackground,
                codeHeaderBackground = colorScheme.surfaceContainerHighest,
                tableHeaderBackground = colorScheme.surfaceContainerHigh,
                tableBorder = colorScheme.outlineVariant,
                diffAddBackground = if (dark) Color(0x3334D399) else Color(0x3326A641),
                diffDeleteBackground = if (dark) Color(0x33F87171) else Color(0x33DC2626),
                diffHunkBackground = if (dark) Color(0x3356B6C2) else Color(0x330550AE),
                linkColor = colorScheme.primary,
                quoteBar = colorScheme.outlineVariant,
                bodyTextStyle = typography.bodyLarge,
                codeTextStyle = typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                mathTextStyle = typography.bodyLarge.copy(fontFamily = FontFamily.Monospace),
                headingStyles = listOf(
                    typography.headlineMedium.copy(fontWeight = FontWeight.Bold),
                    typography.headlineSmall.copy(fontWeight = FontWeight.Bold),
                    typography.titleLarge.copy(fontWeight = FontWeight.SemiBold),
                    typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                    typography.bodyLarge.copy(fontWeight = FontWeight.SemiBold),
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
