// Table projection from the Rust IR: headers, rows, alignments and the
// fold threshold the renderer applies. The old client-side table parser is
// gone; these assertions migrate its table semantics onto the shared engine.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown tables")
struct MarkdownTableTests {
    private func parse(_ text: String) -> MarkdownDocument {
        StreamMarkdownEngine.parse(text, options: defaultMarkdownParseOptions())
    }

    private func tables(in document: MarkdownDocument) -> [MarkdownBlockKind] {
        document.blocks.compactMap { block in
            if case .table = block.kind { return block.kind }
            return nil
        }
    }

    private func cellText(_ inlines: [MarkdownInlineSpan]) -> String {
        InlineTextBuilder.plainText(inlines, configuration: StreamMarkdownConfiguration())
    }

    @Test("a pipe table parses into headers, rows and alignments")
    func tableProjection() {
        let document = parse("""
        | Name | Result |
        | :--- | ---: |
        | Unit | **Passed** |
        | UI | Passed |
        """)
        let table = tables(in: document).first
        guard case .table(let alignments, let headers, let rows)? = table else {
            Issue.record("expected one table")
            return
        }
        #expect(alignments == [.left, .right])
        #expect(headers.map(cellText) == ["Name", "Result"])
        #expect(rows.count == 2)
        #expect(rows.map { $0.map(cellText) } == [["Unit", "Passed"], ["UI", "Passed"]])
        #expect(rows[0][1].contains { $0.style.bold })
    }

    @Test("a table followed by a paragraph keeps both blocks in order")
    func tableAndParagraph() {
        let document = parse("""
        | Check | State |
        | --- | --- |
        | HTTPS | ok |

        After the table.
        """)
        let roots = document.rootIds.compactMap { id in
            document.blocks.indices.contains(Int(id)) ? document.blocks[Int(id)] : nil
        }
        #expect(roots.count == 2)
        guard case .table(_, _, let rows)? = roots.first?.kind else {
            Issue.record("expected a table first")
            return
        }
        #expect(rows.count == 1)
        guard case .paragraph(let inlines)? = roots.last?.kind else {
            Issue.record("expected a trailing paragraph")
            return
        }
        #expect(cellText(inlines).contains("After the table."))
    }

    @Test("escaped pipes stay inside their cell")
    func escapedPipe() {
        let document = parse("""
        | A | B |
        | --- | --- |
        | a \\| b | c |
        """)
        guard case .table(_, _, let rows)? = tables(in: document).first else {
            Issue.record("expected a table")
            return
        }
        #expect(rows.count == 1)
        #expect(cellText(rows[0][0]) == "a | b")
    }

    @Test("a pipe paragraph without a delimiter row stays a paragraph")
    func malformedTableStaysText() {
        let document = parse("| not | a table |\njust text")
        #expect(tables(in: document).isEmpty)
        let text = document.blocks.compactMap { block -> String? in
            if case .paragraph(let inlines) = block.kind { return cellText(inlines) }
            return nil
        }.joined(separator: "\n")
        #expect(text.contains("|"))
    }

    @Test("center alignment is preserved")
    func centerAlignment() {
        let document = parse("""
        | A | B |
        | :---: | --- |
        | 1 | 2 |
        """)
        guard case .table(let alignments, _, _)? = tables(in: document).first else {
            Issue.record("expected a table")
            return
        }
        #expect(alignments == [.center, .none])
    }

    @Test("long tables keep every row in the IR and fold in the renderer")
    func longTablesFoldInRenderer() {
        var lines = ["| n | value |", "| --- | --- |"]
        for index in 0..<40 { lines.append("| \(index) | v\(index) |") }
        let document = parse(lines.joined(separator: "\n"))
        guard case .table(_, _, let rows)? = tables(in: document).first else {
            Issue.record("expected a table")
            return
        }
        #expect(rows.count == 40)
        #expect(StreamMarkdownConfiguration().foldTableRowThreshold == 30)
    }

    @Test("inline code and math survive inside table cells")
    func cellInlineContent() {
        let document = parse("""
        | Syntax | Meaning |
        | --- | --- |
        | `$x$` | math |
        """)
        guard case .table(_, _, let rows)? = tables(in: document).first else {
            Issue.record("expected a table")
            return
        }
        #expect(rows[0][0].contains { span in
            if case .code(let value) = span.kind { return value == "$x$" }
            return false
        })
    }
}
