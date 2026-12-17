package com.whalerein.android.ui.conversation

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.whalerein.streammarkdown.model.MarkdownAlertKind
import com.whalerein.streammarkdown.model.MarkdownBlock
import com.whalerein.streammarkdown.model.MarkdownBlockKind
import com.whalerein.streammarkdown.model.MarkdownDocument
import com.whalerein.streammarkdown.model.MarkdownHighlightKind
import com.whalerein.streammarkdown.model.MarkdownHighlightSpan
import com.whalerein.streammarkdown.model.MarkdownInlineKind
import com.whalerein.streammarkdown.model.MarkdownInlineLink
import com.whalerein.streammarkdown.model.MarkdownInlineSpan
import com.whalerein.streammarkdown.model.MarkdownInlineStyle
import com.whalerein.streammarkdown.model.MarkdownListItem
import com.whalerein.streammarkdown.model.MarkdownTableAlignment
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme
import com.whalerein.streammarkdown.ui.StreamMarkdown

/**
 * Debug showcase for `:stream-markdown-compose`.
 *
 * Builds the arena IR directly in Kotlin, so it needs no backend, no device and no
 * Rust parser. It covers every block and inline kind, the highlight palette, the
 * 17 registered languages, a diff block, a 31-row table, deep nesting, alerts,
 * details, footnotes and an unfinished streaming code block. A debug gallery
 * screen or a Compose preview can host it.
 *
 * All content is synthetic; no user data is used.
 */
@Composable
fun StreamMarkdownShowcase(modifier: Modifier = Modifier) {
    val document = remember { showcaseDocument() }
    val config = remember {
        StreamMarkdownConfig(
            onOpenLink = {},
            onCopyCode = {},
            onCopyLatex = {},
        )
    }
    Surface(modifier = modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .background(MaterialTheme.colorScheme.background)
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = "StreamMarkdown showcase",
                style = MaterialTheme.typography.titleLarge,
            )
            StreamMarkdown(
                document = document,
                theme = StreamMarkdownTheme.fromMaterial3(MaterialTheme.colorScheme),
                config = config,
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

/** The showcase corpus. Pure Kotlin so it runs without the Rust bridge. */
fun showcaseDocument(): MarkdownDocument {
    val builder = ShowcaseBuilder()
    builder.heading(1, "StreamMarkdown")
    builder.paragraph(
        listOf(
            span("Rendered offline by the "),
            span("stream-markdown-compose", style = MarkdownInlineStyle(bold = true)),
            span(" module. Inline math "),
            span("E = mc^2", math = true),
            span(" and inline code "),
            span("val x = 1", code = true),
            span(" coexist with "),
            span("a safe link", link = MarkdownInlineLink("https://example.test/docs", allowed = true)),
            span(" and a blocked "),
            span("javascript: link", link = MarkdownInlineLink("javascript:alert(1)", allowed = false)),
            span(" that never becomes clickable."),
        ),
    )

    builder.heading(2, "All 17 languages")
    showcaseLanguages.forEach { (language, sample) ->
        builder.code(language, sample)
    }
    builder.code(
        "diff",
        "--- a/file\n+++ b/file\n@@ -1,2 +1,3 @@\n context\n-removed\n+added\n",
    )

    builder.heading(2, "Math")
    builder.math("\\sum_{i=0}^{n} i^2 = \\frac{n(n+1)(2n+1)}{6}", closed = true)
    builder.math("\\int_0^1 x^2 dx", closed = false)

    builder.heading(2, "Lists and tasks")
    builder.list(
        ordered = false,
        items = listOf(
            builder.listItemWith(builder.childParagraph("Unordered item")),
            builder.listItemWith(builder.childParagraph("Task done"), checked = true),
            builder.listItemWith(builder.childParagraph("Task open"), checked = false),
        ),
    )
    builder.list(
        ordered = true,
        startIndex = 3,
        items = listOf(
            builder.listItemWith(
                builder.childParagraph("Nested list parent"),
                builder.nestedList(),
            ),
        ),
    )

    builder.heading(2, "Alerts, details and footnotes")
    builder.alert(MarkdownAlertKind.Note, "GitHub alerts render with semantic colors.")
    builder.alert(MarkdownAlertKind.Warning, "This one uses the warning slot.")
    builder.details(
        summary = listOf(span("Details summary")),
        children = listOf(builder.childParagraph("Hidden child content that expands on tap.")),
    )
    builder.footnote("note", listOf(builder.childParagraph("Footnote body text.")))
    builder.rule()

    builder.heading(2, "31 row table")
    builder.table(
        alignments = listOf(
            MarkdownTableAlignment.Left,
            MarkdownTableAlignment.Center,
            MarkdownTableAlignment.Right,
            MarkdownTableAlignment.None,
        ),
        header = listOf("Left", "Center", "Right", "Default"),
        rows = (1..31).map { index ->
            listOf(
                listOf(span("row $index")),
                listOf(span("center")),
                listOf(span("$index")),
                listOf(span("none")),
            )
        },
    )

    builder.heading(2, "Deep nesting")
    builder.deepNesting(depth = 8)

    builder.heading(2, "Streaming")
    builder.code("kotlin", "fun streaming() {\n    val open = true", closed = false)
    return MarkdownDocument(blocks = builder.blocks.toList(), rootIds = builder.rootIds.toList())
}

private val showcaseLanguages: List<Pair<String, String>> = listOf(
    "rust" to "fn main() { println!(\"hi\"); }",
    "swift" to "let value = 1",
    "typescript" to "const value: number = 1",
    "javascript" to "const value = 1",
    "python" to "value = 1",
    "go" to "func main() {}",
    "c" to "int main(void) { return 0; }",
    "cpp" to "int main() { return 0; }",
    "java" to "final class Main {}",
    "kotlin" to "val value = 1",
    "bash" to "echo \"hi\"",
    "json" to "{\"value\": 1}",
    "toml" to "value = 1",
    "yaml" to "value: 1",
    "html" to "<p>hi</p>",
    "css" to "p { color: red; }",
    "sql" to "SELECT 1;",
)

private fun span(
    value: String,
    style: MarkdownInlineStyle = MarkdownInlineStyle(),
    link: MarkdownInlineLink? = null,
    math: Boolean = false,
    code: Boolean = false,
): MarkdownInlineSpan {
    val kind = when {
        math -> MarkdownInlineKind.Math(value)
        code -> MarkdownInlineKind.Code(value)
        else -> MarkdownInlineKind.Text(value)
    }
    return MarkdownInlineSpan(kind = kind, style = style, link = link)
}

/** Small arena builder that keeps stable ids unique like the Rust kernel does. */
private class ShowcaseBuilder {
    val blocks = mutableListOf<MarkdownBlock>()
    val rootIds = mutableListOf<Int>()

    private fun append(kind: MarkdownBlockKind): Int {
        val id = blocks.size
        blocks.add(MarkdownBlock(stableId = (id + 1).toULong(), kind = kind))
        return id
    }

    private fun addRoot(kind: MarkdownBlockKind): Int = append(kind).also { rootIds.add(it) }

    fun paragraph(inlines: List<MarkdownInlineSpan>) = addRoot(MarkdownBlockKind.Paragraph(inlines))

    fun childParagraph(text: String): Int =
        append(MarkdownBlockKind.Paragraph(listOf(span(text))))

    fun heading(level: Int, title: String): Int =
        addRoot(MarkdownBlockKind.Heading(level = level, inlines = listOf(span(title))))

    fun code(language: String?, content: String, closed: Boolean = true): Int = addRoot(
        MarkdownBlockKind.Code(
            language = language,
            content = content,
            spans = showcaseHighlight(language, content),
            isClosed = closed,
        ),
    )

    fun math(latex: String, closed: Boolean): Int =
        addRoot(MarkdownBlockKind.MathBlock(latex = latex, isClosed = closed))

    fun list(ordered: Boolean, startIndex: Int = 1, items: List<MarkdownListItem>): Int =
        addRoot(MarkdownBlockKind.ListBlock(ordered = ordered, startIndex = startIndex, items = items))

    fun listItemWith(vararg childIds: Int, checked: Boolean? = null): MarkdownListItem =
        MarkdownListItem(checked = checked, childBlockIds = childIds.toList())

    fun nestedList(): Int {
        val first = childParagraph("Nested child")
        val second = childParagraph("Another child")
        return append(
            MarkdownBlockKind.ListBlock(
                ordered = false,
                startIndex = 1,
                items = listOf(
                    MarkdownListItem(checked = null, childBlockIds = listOf(first)),
                    MarkdownListItem(checked = null, childBlockIds = listOf(second)),
                ),
            ),
        )
    }

    fun alert(kind: MarkdownAlertKind, message: String): Int {
        val child = childParagraph(message)
        return addRoot(MarkdownBlockKind.Quote(alert = kind, childBlockIds = listOf(child)))
    }

    fun details(summary: List<MarkdownInlineSpan>, children: List<Int>): Int =
        addRoot(MarkdownBlockKind.Details(summary = summary, childBlockIds = children))

    fun footnote(label: String, children: List<Int>): Int =
        addRoot(MarkdownBlockKind.FootnoteDefinition(label = label, childBlockIds = children))

    fun rule(): Int = addRoot(MarkdownBlockKind.Rule)

    fun table(
        alignments: List<MarkdownTableAlignment>,
        header: List<String>,
        rows: List<List<List<MarkdownInlineSpan>>>,
    ): Int = addRoot(
        MarkdownBlockKind.Table(
            alignments = alignments,
            headers = header.map { cell -> listOf(span(cell)) },
            rows = rows,
        ),
    )

    /** Builds `depth` nested quotes; only the outermost block is a root. */
    fun deepNesting(depth: Int) {
        var child = childParagraph("innermost")
        repeat(depth - 1) {
            child = append(MarkdownBlockKind.Quote(alert = null, childBlockIds = listOf(child)))
        }
        addRoot(MarkdownBlockKind.Quote(alert = null, childBlockIds = listOf(child)))
    }
}

/** Synthetic highlight span exercising the palette for each showcased language. */
private fun showcaseHighlight(language: String?, content: String): List<MarkdownHighlightSpan> {
    if (content.isEmpty()) return emptyList()
    val firstToken = content.substringBefore(' ')
    if (firstToken.isEmpty()) return emptyList()
    val endByte = firstToken.toByteArray(Charsets.UTF_8).size
    val kind = when (language) {
        "diff" -> MarkdownHighlightKind.DiffAdd
        "json", "html", "css" -> MarkdownHighlightKind.String
        "sql" -> MarkdownHighlightKind.Keyword
        "python" -> MarkdownHighlightKind.Function
        else -> MarkdownHighlightKind.Keyword
    }
    return listOf(MarkdownHighlightSpan(start = 0, end = endByte, kind = kind))
}
