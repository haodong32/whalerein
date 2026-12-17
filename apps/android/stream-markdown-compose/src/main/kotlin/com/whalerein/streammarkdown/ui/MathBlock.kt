package com.whalerein.streammarkdown.ui

import androidx.compose.foundation.Image
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.whalerein.streammarkdown.math.MathFallbackPolicy
import com.whalerein.streammarkdown.math.MathRenderRequest
import com.whalerein.streammarkdown.math.MathRenderResult
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownConfig
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownCopy
import com.whalerein.streammarkdown.theme.LocalStreamMarkdownTheme

/**
 * A display formula block.
 *
 * - typeset through the host [com.whalerein.streammarkdown.math.MathRenderer] when
 *   one is configured; otherwise (and while a `$$...$$` block is still streaming
 *   or the renderer fails) the raw LaTeX is drawn in monospace with zero layout
 *   jump and no crash;
 * - the formula image scrolls horizontally on its own, never the message;
 * - long-press copies the raw LaTeX through
 *   [com.whalerein.streammarkdown.theme.StreamMarkdownConfig.onCopyLatex];
 * - the accessibility label is always the raw LaTeX, so TalkBack reads the
 *   formula instead of announcing an unlabeled image.
 */
@Composable
fun MathBlock(
    latex: String,
    isClosed: Boolean,
    modifier: Modifier = Modifier,
) {
    val theme = checkNotNull(LocalStreamMarkdownTheme.current)
    val config = LocalStreamMarkdownConfig.current
    val copy = LocalStreamMarkdownCopy.current
    val density = LocalDensity.current
    val renderer = config.mathRenderer
    val shouldFallback = MathFallbackPolicy.shouldRenderText(
        latex = latex,
        isClosed = isClosed,
        rendererAvailable = renderer != null,
    )
    val request = with(density) {
        MathRenderRequest(
            fontSizePx = theme.mathTextStyle.fontSize.toPx(),
            fontScale = density.fontScale,
            color = theme.colorScheme.onSurface,
            inline = false,
        )
    }
    val result = remember(latex, request, renderer, isClosed) {
        if (renderer == null || !isClosed) null else renderer.render(latex, request)
    }
    val bitmap = (result as? MathRenderResult.Bitmap)?.takeIf { MathFallbackPolicy.isUsable(it) }
    val copyAction = config.onCopyLatex
    val longPress = if (copyAction != null) {
        Modifier.combinedClickable(
            onClick = {},
            onLongClickLabel = copy.copyLatex,
            onLongClick = { copyAction(latex) },
        )
    } else {
        Modifier
    }
    val semanticsModifier = Modifier
        .semantics { contentDescription = latex }
        .testTag("stream-markdown.math")

    if (shouldFallback || bitmap == null) {
        val fallback = if (latex.isBlank()) copy.math else latex
        SelectionContainer(
            modifier = modifier
                .fillMaxWidth()
                .then(semanticsModifier)
                .then(longPress)
                .padding(vertical = 4.dp),
        ) {
            Text(
                text = fallback,
                style = theme.mathTextStyle,
                color = if (isClosed) theme.colorScheme.onSurface else theme.colorScheme.onSurfaceVariant,
            )
        }
        return
    }
    Box(
        modifier = modifier
            .fillMaxWidth()
            .then(semanticsModifier)
            .then(longPress),
        contentAlignment = Alignment.Center,
    ) {
        Row(
            modifier = Modifier.horizontalScroll(rememberScrollState()).padding(vertical = 4.dp),
            horizontalArrangement = Arrangement.Center,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Image(
                bitmap = bitmap.image,
                contentDescription = latex,
                modifier = Modifier.semantics { contentDescription = latex },
            )
        }
    }
}
