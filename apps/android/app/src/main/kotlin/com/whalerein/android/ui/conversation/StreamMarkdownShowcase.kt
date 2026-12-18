package com.whalerein.android.ui.conversation

import android.content.ClipData
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalUriHandler
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.whalerein.streammarkdown.theme.LocalMarkdownParser
import com.whalerein.streammarkdown.theme.StreamMarkdownConfig
import com.whalerein.streammarkdown.theme.StreamMarkdownTheme
import com.whalerein.streammarkdown.ui.StreamMarkdown
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Debug showcase for `:stream-markdown-compose`, aligned 1:1 with iOS
 * `StreamMarkdownShowcaseView` + `StreamMarkdownShowcaseSample`.
 *
 * Parses the exact same synthetic Markdown sample through the real Rust kernel
 * (`RustMarkdownParser`) and replays a simulated token-by-token streaming
 * session (~60 chunks/s, coalesced to ~30 Hz by the component).
 */
@Composable
fun StreamMarkdownShowcase(modifier: Modifier = Modifier) {
    val clipboard = LocalClipboard.current
    val uriHandler = LocalUriHandler.current
    val scope = rememberCoroutineScope()

    var streamedText by remember { mutableStateOf("") }
    var isStreaming by remember { mutableStateOf(false) }
    var replayGeneration by remember { mutableIntStateOf(0) }

    LaunchedEffect(Unit) { RustMarkdownParser.warmUp() }

    LaunchedEffect(replayGeneration) {
        streamedText = ""
        isStreaming = true
        for (chunk in StreamMarkdownShowcaseSample.streamingChunks) {
            streamedText += chunk
            delay(16L)
        }
        isStreaming = false
    }

    val theme = StreamMarkdownTheme.fromMaterial3(MaterialTheme.colorScheme)
    val config = remember(clipboard, uriHandler, scope) {
        StreamMarkdownConfig(
            parser = RustMarkdownParser,
            mathRenderer = RustMathRenderer,
            onOpenLink = { url -> runCatching { uriHandler.openUri(url) } },
            onCopyCode = { code ->
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("code", code)))
                }
            },
            onCopyLatex = { latex ->
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("latex", latex)))
                }
            },
            customCodeBlock = { language, content ->
                if (language?.equals("mermaid", ignoreCase = true) == true) {
                    ShowcaseMermaidPlaceholder(content)
                    true
                } else {
                    false
                }
            },
        )
    }

    CompositionLocalProvider(LocalMarkdownParser provides RustMarkdownParser) {
        Surface(modifier = modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .verticalScroll(rememberScrollState())
                    .padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text(
                                text = "Simulated streaming session",
                                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            )
                            Surface(
                                color = if (isStreaming) {
                                    MaterialTheme.colorScheme.primaryContainer
                                } else {
                                    MaterialTheme.colorScheme.secondaryContainer
                                },
                                shape = CircleShape,
                            ) {
                                Text(
                                    text = if (isStreaming) "streaming" else "committed",
                                    style = MaterialTheme.typography.labelSmall,
                                    color = if (isStreaming) {
                                        MaterialTheme.colorScheme.onPrimaryContainer
                                    } else {
                                        MaterialTheme.colorScheme.onSecondaryContainer
                                    },
                                    modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                                )
                            }
                        }
                        Text(
                            text = "${streamedText.toByteArray().size} of ${StreamMarkdownShowcaseSample.streamingSourceBytes} bytes",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    FilledTonalButton(onClick = { replayGeneration += 1 }) {
                        Text("Replay")
                    }
                }

                StreamMarkdown(
                    text = streamedText,
                    isStreaming = isStreaming,
                    theme = theme,
                    config = config,
                    modifier = Modifier.fillMaxWidth(),
                )

                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

                Text(
                    text = "Complete sample",
                    style = MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.SemiBold),
                )

                StreamMarkdown(
                    text = StreamMarkdownShowcaseSample.full,
                    isStreaming = false,
                    theme = theme,
                    config = config,
                    modifier = Modifier.fillMaxWidth(),
                )

                Spacer(modifier = Modifier.padding(bottom = 24.dp))
            }
        }
    }
}

@Composable
private fun ShowcaseMermaidPlaceholder(content: String) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        color = MaterialTheme.colorScheme.tertiaryContainer.copy(alpha = 0.45f),
        shape = RoundedCornerShape(16.dp),
    ) {
        Column(
            modifier = Modifier.padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                text = "Custom code-block slot (mermaid)",
                style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                color = MaterialTheme.colorScheme.onTertiaryContainer,
            )
            Text(
                text = content.trimEnd(),
                style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/**
 * Exact parity sample matching iOS `StreamMarkdownShowcaseSample.swift`.
 */
private object StreamMarkdownShowcaseSample {
    val full: String by lazy { buildFull() }
    val streamingSource: String by lazy { buildStreamingSource() }
    val streamingSourceBytes: Int by lazy { streamingSource.toByteArray().size }
    val streamingChunks: List<String> by lazy { streamingSource.chunked(24) }

    private fun buildFull(): String {
        val parts = mutableListOf(
            "# StreamMarkdown showcase",
            "",
            "One paragraph exercising **bold**, *italic*, ~~strikethrough~~, `inline code`, a " +
                "[safe link](https://example.com/docs), an image ![diagram](https://example.com/diagram.png) " +
                "(alt text only, never fetched) and an inline formula \$E = mc^2\$.",
            "",
            "A hard break follows here.<br>A second line after the break.",
            "",
            "## Headings",
            "",
            "### Heading level three",
            "",
            "#### Heading level four",
            "",
            "##### Heading level five",
            "",
            "###### Heading level six",
            "",
            "## Nested lists",
            "",
            "1. Ordered item one",
            "   - bullet below one",
            "     - bullet below two",
            "       - bullet below three",
            "         - bullet below four",
            "           - bullet below five",
            "             - bullet below six",
            "   - [x] completed task",
            "   - [ ] pending task",
            "2. Ordered item two",
            "",
            "## Quotes and alerts",
            "",
            "> A plain block quote with **emphasis** and a child paragraph.",
            ">",
            "> > A nested quote inside the quote.",
            "",
            "> [!NOTE]",
            "> An informational note.",
            "",
            "> [!TIP]",
            "> A helpful tip.",
            "",
            "> [!IMPORTANT]",
            "> Something important.",
            "",
            "> [!WARNING]",
            "> Something to be careful about.",
            "",
            "> [!CAUTION]",
            "> Something to avoid.",
            "",
            "---",
            "",
            "## Details, footnotes and formulas",
            "",
            "<details>",
            "<summary>Collapsible detail</summary>",
            "",
            "A paragraph inside the disclosure, with `code` and a list.",
            "",
            "- detail bullet",
            "",
            "</details>",
            "",
            "A footnote reference[^note] sits in this paragraph.",
            "",
            "[^note]: The footnote definition paragraph.",
            "",
            "Block formula:",
            "",
            "\$\$",
            "\\int_0^1 x^2 \\, dx = \\frac{1}{3}",
            "\$\$",
            "",
            "Bracket formula:",
            "",
            "\\[",
            "\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}",
            "\\]",
            "",
            "Parenthesised inline math \\(\\alpha + \\beta\\) and dollar inline math \$a^2+b^2=c^2\$.",
            "",
            "## Deep nesting",
            "",
            deepNesting(),
            "",
            "## 17 languages, the tsx alias and diff",
            "",
        )
        for ((language, snippet) in languageSnippets) {
            parts += "```$language"
            parts += snippet
            parts += "```"
            parts += ""
        }
        parts += "```diff"
        parts += "+ added line"
        parts += "- removed line"
        parts += "@@ hunk header @@"
        parts += " context line"
        parts += "```"
        parts += ""
        parts += "## Huge table"
        parts += ""
        parts += hugeTable()
        parts += ""
        parts += "## Custom code-block slot"
        parts += ""
        parts += "```mermaid"
        parts += "graph TD; A-->B;"
        parts += "```"
        return parts.joinToString("\n")
    }

    private fun buildStreamingSource(): String {
        val parts = mutableListOf(
            "# Streaming session",
            "",
            "This text is appended in token-sized chunks while `isStreaming` is true, so the " +
                "component re-parses the growing document and coalesces redraws to about 30 Hz.",
            "",
            "1. First streamed item",
            "2. Second streamed item",
            "   - [x] streamed task",
            "",
            "```swift",
        )
        for (index in 0 until 24) {
            parts += "let streamedValue$index = $index * 3"
        }
        parts += "```"
        parts += ""
        parts += "| Step | State |"
        parts += "| --- | --- |"
        for (step in 1..8) {
            parts += "| $step | appended |"
        }
        parts += ""
        parts += "An inline formula \$\\lim_{n \\to \\infty} \\frac{1}{n} = 0\$ arrives mid-stream."
        parts += ""
        parts += "> [!TIP]"
        parts += "> The closing streamed paragraph is committed when streaming ends."
        return parts.joinToString("\n")
    }

    private fun deepNesting(): String {
        val lines = mutableListOf<String>()
        for (level in 1..20) {
            lines += "> ".repeat(level) + "Quote depth $level."
        }
        for (level in 1..6) {
            lines += "  ".repeat(level - 1) + "- Nesting level $level"
        }
        return lines.joinToString("\n")
    }

    private fun hugeTable(): String {
        val lines = mutableListOf("| Row | Kind | Value | Note |", "| ---: | :--- | :---: | --- |")
        for (row in 1..40) {
            lines += "| $row | synthetic | ${row * 7} | row $row of the oversized table |"
        }
        return lines.joinToString("\n")
    }

    private val languageSnippets: List<Pair<String, String>> = listOf(
        "rust" to "fn main() {\n    let values: Vec<u32> = (0..4).collect();\n    println!(\"{:?}\", values);\n}",
        "swift" to "struct Item {\n    let title: String\n}\nprint(Item(title: \"demo\"))",
        "typescript" to "const total = [1, 2, 3].reduce((sum, value) => sum + value, 0);",
        "tsx" to "export const Badge = () => <span className=\"badge\">new</span>;",
        "javascript" to "function greet(name) {\n  return `hello \${name}`;\n}",
        "python" to "def greet(name: str) -> str:\n    return f\"hello {name}\"",
        "go" to "func main() {\n\tfmt.Println(\"hello\")\n}",
        "c" to "int main(void) {\n    return 0;\n}",
        "cpp" to "#include <vector>\nint main() { std::vector<int> values{1, 2}; }",
        "java" to "class Demo {\n    int value = 42;\n}",
        "kotlin" to "fun main() {\n    println(\"hello\")\n}",
        "bash" to "for file in src/*.swift; do\n  echo \"\$file\"\ndone",
        "json" to "{\"name\": \"demo\", \"count\": 3, \"active\": true}",
        "toml" to "[package]\nname = \"demo\"\nversion = \"0.1.0\"",
        "yaml" to "name: demo\nitems:\n  - one\n  - two",
        "html" to "<section class=\"card\"><h2>Demo</h2></section>",
        "css" to ".card {\n  display: flex;\n  gap: 8px;\n}",
        "sql" to "SELECT id, name FROM items WHERE active = 1 ORDER BY id;",
    )
}
