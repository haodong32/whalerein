package com.whalerein.streammarkdown.math

import androidx.compose.runtime.Immutable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap

/**
 * One math typesetting request. [fontSizePx] already includes the current font
 * scale, so implementations can key their layout cache on `(latex, fontSizePx)`.
 */
@Immutable
data class MathRenderRequest(
    val fontSizePx: Float,
    val fontScale: Float,
    val color: Color? = null,
    val inline: Boolean = false,
)

/** Result of [MathRenderer.render]. */
sealed interface MathRenderResult {
    /**
     * Offline typeset formula. [baselineFraction] is the fraction of the image
     * height where the formula baseline sits; the renderer uses it to align
     * inline formulas with surrounding text.
     */
    @Immutable
    data class Bitmap(
        val image: ImageBitmap,
        val baselineFraction: Float = 0.8f,
    ) : MathRenderResult

    /** Signals that the formula cannot be typeset and the raw LaTeX should be shown. */
    @Immutable
    data class Unsupported(val reason: String? = null) : MathRenderResult
}

/**
 * Host-supplied LaTeX typesetting seam.
 *
 * The module deliberately ships **no** math engine: the accepted engine must be
 * choosable by the host without affecting the module's license or R8 surface.
 * WhaleRein evaluated JLaTeXMath for Android and rejected it for independent
 * publishing (GPL-2.0; see `.local-docs/acceptance/android-math-poc.md`), so the
 * default path is the module's plain monospace fallback.
 *
 * Implementations must be fast and cache results: the renderer may call
 * [render] while streaming, and [MathBlock] invokes it from composition.
 */
interface MathRenderer {
    /** Typesets [latex] or returns null/[MathRenderResult.Unsupported] to degrade to text. */
    fun render(latex: String, request: MathRenderRequest): MathRenderResult?
}

/**
 * Pure fallback policy shared by block and inline formulas.
 *
 * Streaming (unclosed) formulas and invalid typesetting output always degrade to
 * monospace raw LaTeX; an absent renderer degrades too. The UI never draws a blank
 * or broken formula.
 */
object MathFallbackPolicy {
    /** True when the renderer should not be asked and the raw LaTeX must be drawn. */
    fun shouldRenderText(
        latex: String,
        isClosed: Boolean,
        rendererAvailable: Boolean,
        renderFailed: Boolean = false,
    ): Boolean {
        if (latex.isBlank()) return true
        if (!isClosed) return true
        if (!rendererAvailable) return true
        return renderFailed
    }

    /** True when a [MathRenderResult] is usable output. */
    fun isUsable(result: MathRenderResult?): Boolean = when (result) {
        is MathRenderResult.Bitmap -> result.image.width > 0 && result.image.height > 0
        is MathRenderResult.Unsupported, null -> false
    }
}
