package com.whalerein.android.ui.conversation

import android.graphics.Bitmap
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.toArgb
import com.whalerein.android.corebridge.MarkdownMathRenderOptions
import com.whalerein.android.corebridge.renderMath
import com.whalerein.streammarkdown.math.MathRenderRequest
import com.whalerein.streammarkdown.math.MathRenderResult
import com.whalerein.streammarkdown.math.MathRenderer
import java.nio.ByteBuffer
import java.util.LinkedHashMap

/**
 * Rust-backed offline LaTeX [MathRenderer] powered by `stream-markdown-math`
 * (RaTeX: MIT engine, KaTeX fonts under OFL-1.1).
 *
 * Caches decoded [MathRenderResult.Bitmap] instances in a bounded LRU so
 * Compose recompositions never re-cross JNI or re-upload pixel buffers.
 */
object RustMathRenderer : MathRenderer {

    private const val BITMAP_CACHE_CAPACITY = 128
    private const val REFERENCE_SCALE = 3.0f

    private data class CacheKey(
        val latex: String,
        val fontSizePxBits: Int,
        val colorArgb: Int,
        val inline: Boolean,
    )

    private val lock = Any()
    private val cache = object : LinkedHashMap<CacheKey, MathRenderResult>(
        BITMAP_CACHE_CAPACITY,
        0.75f,
        true,
    ) {
        override fun removeEldestEntry(
            eldest: MutableMap.MutableEntry<CacheKey, MathRenderResult>?,
        ): Boolean = size > BITMAP_CACHE_CAPACITY
    }

    override fun render(latex: String, request: MathRenderRequest): MathRenderResult? {
        val trimmed = latex.trim()
        if (trimmed.isEmpty() || request.fontSizePx <= 0f) return null

        val colorArgb = (request.color ?: Color(0xFF111827)).toArgb()
        val key = CacheKey(
            latex = trimmed,
            fontSizePxBits = request.fontSizePx.toBits(),
            colorArgb = colorArgb,
            inline = request.inline,
        )
        synchronized(lock) { cache[key] }?.let { return it }

        val r = (colorArgb ushr 16) and 0xFF
        val g = (colorArgb ushr 8) and 0xFF
        val b = colorArgb and 0xFF
        val a = (colorArgb ushr 24) and 0xFF
        val colorRgba = ((r shl 24) or (g shl 16) or (b shl 8) or a).toUInt()

        // Express the requested physical pixel size as (fontSizePt * scale) so
        // the rasterized bitmap matches Android's density and fontScale 1:1.
        val scale = REFERENCE_SCALE
        val fontSizePt = (request.fontSizePx / scale).coerceIn(6.0f, 96.0f)

        val rendered = runCatching {
            renderMath(
                latex = trimmed,
                options = MarkdownMathRenderOptions(
                    fontSizePt = fontSizePt,
                    scale = scale,
                    colorRgba = colorRgba,
                    displayMode = !request.inline,
                ),
            )
        }.getOrNull() ?: return MathRenderResult.Unsupported("rust render_math returned null")

        val width = rendered.widthPx.toInt()
        val height = rendered.heightPx.toInt()
        if (width <= 0 || height <= 0 || rendered.rgba.size < width * height * 4) {
            return MathRenderResult.Unsupported("empty math bitmap")
        }

        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(rendered.rgba))
        val result = MathRenderResult.Bitmap(
            image = bitmap.asImageBitmap(),
            baselineFraction = rendered.baselineFraction,
        )
        synchronized(lock) { cache[key] = result }
        return result
    }
}
