// Backend-free StreamMarkdown sample for the Debug showcase.
//
// Every construct the component renders is represented here: headings, inline
// styling, links, images (alt only), inline/block formulas, nested ordered and
// task lists, quotes and all five GitHub alerts, `<details>`, footnotes, rules,
// the 17 registered languages plus the `tsx` alias and `diff`, a 40-row table and
// deep nesting. The text is synthetic: no user content, no secrets, no network
// URLs are fetched by the renderer.

#if DEBUG
import Foundation

enum StreamMarkdownShowcaseSample {
    /// The complete static sample.
    static let full = buildFull()

    /// A short document used by the simulated streaming session.
    static let streamingSource = buildStreamingSource()

    /// Token-sized appends (20-40 bytes) that mimic a model streaming a reply.
    static let streamingChunks = chunks(of: streamingSource, size: 24)

    private static func buildFull() -> String {
        var parts: [String] = [
            "# StreamMarkdown showcase",
            "",
            "One paragraph exercising **bold**, *italic*, ~~strikethrough~~, `inline code`, a "
                + "[safe link](https://example.com/docs), an image ![diagram](https://example.com/diagram.png) "
                + "(alt text only, never fetched) and an inline formula $E = mc^2$.",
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
            "$$",
            "\\int_0^1 x^2 \\, dx = \\frac{1}{3}",
            "$$",
            "",
            "Bracket formula:",
            "",
            "\\[",
            "\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}",
            "\\]",
            "",
            "Parenthesised inline math \\(\\alpha + \\beta\\) and dollar inline math $a^2+b^2=c^2$.",
            "",
            "## Deep nesting",
            "",
            deepNesting,
            "",
            "## 17 languages, the tsx alias and diff",
            "",
        ]
        for (language, snippet) in languageSnippets {
            parts.append("```\(language)")
            parts.append(snippet)
            parts.append("```")
            parts.append("")
        }
        parts.append("```diff")
        parts.append("+ added line")
        parts.append("- removed line")
        parts.append("@@ hunk header @@")
        parts.append(" context line")
        parts.append("```")
        parts.append("")
        parts.append("## Huge table")
        parts.append("")
        parts.append(hugeTable)
        parts.append("")
        parts.append("## Custom code-block slot")
        parts.append("")
        parts.append("```mermaid")
        parts.append("graph TD; A-->B;")
        parts.append("```")
        return parts.joined(separator: "\n")
    }

    private static func buildStreamingSource() -> String {
        var parts: [String] = [
            "# Streaming session",
            "",
            "This text is appended in token-sized chunks while `isStreaming` is true, so the "
                + "component re-parses the growing document and coalesces redraws to about 30 Hz.",
            "",
            "1. First streamed item",
            "2. Second streamed item",
            "   - [x] streamed task",
            "",
            "```swift",
        ]
        for index in 0..<24 {
            parts.append("let streamedValue\(index) = \(index) * 3")
        }
        parts.append("```")
        parts.append("")
        parts.append("| Step | State |")
        parts.append("| --- | --- |")
        for step in 1...8 {
            parts.append("| \(step) | appended |")
        }
        parts.append("")
        parts.append("An inline formula $\\lim_{n \\to \\infty} \\frac{1}{n} = 0$ arrives mid-stream.")
        parts.append("")
        parts.append("> [!TIP]")
        parts.append("> The closing streamed paragraph is committed when streaming ends.")
        return parts.joined(separator: "\n")
    }

    private static var deepNesting: String {
        var lines: [String] = []
        for level in 1...20 {
            lines.append(String(repeating: "> ", count: level) + "Quote depth \(level).")
        }
        for level in 1...6 {
            lines.append(String(repeating: "  ", count: level - 1) + "- Nesting level \(level)")
        }
        return lines.joined(separator: "\n")
    }

    private static var hugeTable: String {
        var lines = ["| Row | Kind | Value | Note |", "| ---: | :--- | :---: | --- |"]
        for row in 1...40 {
            lines.append("| \(row) | synthetic | \(row * 7) | row \(row) of the oversized table |")
        }
        return lines.joined(separator: "\n")
    }

    /// The 17 languages assembled by WhaleRein's host bridge, the `tsx` alias and
    /// a `diff` block. Snippets are deliberately tiny: the showcase exercises the
    /// language dispatch, not full programs.
    private static let languageSnippets: [(String, String)] = [
        ("rust", "fn main() {\n    let values: Vec<u32> = (0..4).collect();\n    println!(\"{:?}\", values);\n}"),
        ("swift", "struct Item {\n    let title: String\n}\nprint(Item(title: \"demo\"))"),
        ("typescript", "const total = [1, 2, 3].reduce((sum, value) => sum + value, 0);"),
        ("tsx", "export const Badge = () => <span className=\"badge\">new</span>;"),
        ("javascript", "function greet(name) {\n  return `hello ${name}`;\n}"),
        ("python", "def greet(name: str) -> str:\n    return f\"hello {name}\""),
        ("go", "func main() {\n\tfmt.Println(\"hello\")\n}"),
        ("c", "int main(void) {\n    return 0;\n}"),
        ("cpp", "#include <vector>\nint main() { std::vector<int> values{1, 2}; }"),
        ("java", "class Demo {\n    int value = 42;\n}"),
        ("kotlin", "fun main() {\n    println(\"hello\")\n}"),
        ("bash", "for file in src/*.swift; do\n  echo \"$file\"\ndone"),
        ("json", "{\"name\": \"demo\", \"count\": 3, \"active\": true}"),
        ("toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\""),
        ("yaml", "name: demo\nitems:\n  - one\n  - two"),
        ("html", "<section class=\"card\"><h2>Demo</h2></section>"),
        ("css", ".card {\n  display: flex;\n  gap: 8px;\n}"),
        ("sql", "SELECT id, name FROM items WHERE active = 1 ORDER BY id;"),
    ]

    private static func chunks(of text: String, size: Int) -> [String] {
        let characters = Array(text)
        var chunks: [String] = []
        var index = 0
        while index < characters.count {
            let end = min(index + size, characters.count)
            chunks.append(String(characters[index..<end]))
            index = end
        }
        return chunks
    }
}

#endif
