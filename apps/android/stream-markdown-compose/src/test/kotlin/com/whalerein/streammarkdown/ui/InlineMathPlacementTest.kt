package com.whalerein.streammarkdown.ui

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class InlineMathPlacementTest {

    @Test
    fun `formula baseline always aligns with text baseline and stays inside box`() {
        val textCenterAboveBaselinePx = 15f // e.g. -(ascent + descent) / 2 for 16sp at 3x
        val cases = listOf(
            // (bitmapHeightPx, baselineFraction)
            44f to 0.91f, // a^2 + b^2 = c^2
            43f to 0.78f, // \alpha + \beta
            58f to 0.71f, // \frac{1}{n}
            72f to 0.35f, // deep descender
        )
        for ((bitmapHeightPx, baselineFraction) in cases) {
            val placement = computeInlineMathPlacement(
                bitmapHeightPx = bitmapHeightPx,
                baselineFraction = baselineFraction,
                textCenterAboveBaselinePx = textCenterAboveBaselinePx,
            )
            // With PlaceholderVerticalAlign.TextCenter, box center sits at
            // y = B - textCenterAboveBaselinePx, so box top sits at
            // y = B - textCenterAboveBaselinePx - boxHeightPx / 2.
            val boxTopRelativeToBaseline = -textCenterAboveBaselinePx - placement.boxHeightPx / 2f
            val formulaBaselineRelativeToBaseline =
                boxTopRelativeToBaseline + placement.topOffsetPx + bitmapHeightPx * baselineFraction

            assertEquals(
                0f,
                formulaBaselineRelativeToBaseline,
                0.001f,
                "baseline drift for h=$bitmapHeightPx f=$baselineFraction",
            )
            assertTrue(
                placement.topOffsetPx >= 0f,
                "formula top must stay inside box",
            )
            assertTrue(
                placement.topOffsetPx + bitmapHeightPx <= placement.boxHeightPx + 0.001f,
                "formula bottom must stay inside box",
            )
        }
    }
}
