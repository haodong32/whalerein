// Markdown image references are never fetched; they render as chips with a
// deliberate external/local/unresolved classification. These tests pin the
// pure decision layer so the rendering policy cannot drift silently.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Markdown image chips")
struct MarkdownImageChipTests {
    private func image(_ alt: String, _ url: String) -> MarkdownInlineSpan {
        MarkdownInlineSpan(
            kind: .image(alt: alt, url: url),
            style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
            link: nil
        )
    }

    private func text(_ value: String) -> MarkdownInlineSpan {
        MarkdownInlineSpan(
            kind: .text(value: value),
            style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
            link: nil
        )
    }

    @Test func a_paragraph_of_one_image_becomes_one_chip() {
        let chips = MarkdownImageChipPresentation.chips(
            for: [image("diagram", "https://example.com/diagram.png")],
            copy: StreamMarkdownCopy()
        )
        #expect(chips?.count == 1)
        #expect(chips?.first?.label == "diagram")
        #expect(chips?.first?.isExternal == true)
        guard case .external(let url)? = chips?.first?.target else {
            Issue.record("expected an external target")
            return
        }
        #expect(url.host() == "example.com")
    }

    @Test func whitespace_runs_and_breaks_do_not_break_image_only_detection() {
        let chips = MarkdownImageChipPresentation.chips(
            for: [
                text("  "),
                image("a", "https://example.com/a.png"),
                MarkdownInlineSpan(kind: .softBreak, style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false), link: nil),
                image("b", "https://example.com/b.png"),
                MarkdownInlineSpan(kind: .hardBreak, style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false), link: nil),
            ],
            copy: StreamMarkdownCopy()
        )
        #expect(chips?.count == 2)
    }

    @Test func mixed_inline_content_keeps_the_text_run() {
        #expect(
            MarkdownImageChipPresentation.chips(
                for: [text("see "), image("a", "https://example.com/a.png")],
                copy: StreamMarkdownCopy()
            ) == nil
        )
        #expect(
            MarkdownImageChipPresentation.chips(
                for: [MarkdownInlineSpan(kind: .code(value: "x"), style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false), link: nil), image("a", "https://example.com/a.png")],
                copy: StreamMarkdownCopy()
            ) == nil
        )
        #expect(MarkdownImageChipPresentation.chips(for: [text("plain")], copy: StreamMarkdownCopy()) == nil)
        #expect(MarkdownImageChipPresentation.chips(for: [], copy: StreamMarkdownCopy()) == nil)
    }

    @Test func external_remote_references_are_tappable() {
        let chips = MarkdownImageChipPresentation.chips(
            for: [image("", "https://example.com/diagram.png")],
            copy: StreamMarkdownCopy()
        )
        #expect(chips?.first?.label == "example.com")
        #expect(chips?.first?.isExternal == true)
    }

    @Test func local_and_relative_references_are_inert() {
        let localChips = MarkdownImageChipPresentation.chips(
            for: [image("", "/Users/private/shots/diagram.png")],
            copy: StreamMarkdownCopy()
        )
        #expect(localChips?.first?.label == "diagram.png")
        #expect(localChips?.first?.isExternal == false)
        guard case .localFile? = localChips?.first?.target else {
            Issue.record("expected a local file target")
            return
        }

        let fileURL = MarkdownImageChipPresentation.chips(
            for: [image("", "file:///tmp/diagram.png")],
            copy: StreamMarkdownCopy()
        )
        #expect(fileURL?.first?.label == "diagram.png")
        #expect(fileURL?.first?.isExternal == false)

        let relative = MarkdownImageChipPresentation.chips(
            for: [image("", "docs/diagram.png")],
            copy: StreamMarkdownCopy()
        )
        #expect(relative?.first?.isExternal == false)
        #expect(relative?.first?.label == StreamMarkdownCopy().image)
    }

    @Test func unsafe_schemes_never_become_tappable() {
        for url in ["javascript:alert(1)", "data:image/png;base64,AAAA", "ftp://example.com/a.png", ""] {
            let target = MarkdownImageChipPresentation.target(for: url)
            #expect(target == .unresolved, "\(url) must stay unresolved")
        }
    }

    @Test func multiple_images_keep_document_order() {
        let chips = MarkdownImageChipPresentation.chips(
            for: [
                image("first", "https://example.com/1.png"),
                image("second", "/tmp/2.png"),
                image("third", "https://example.com/3.png"),
            ],
            copy: StreamMarkdownCopy()
        )
        #expect(chips?.map(\.label) == ["first", "second", "third"])
        #expect(chips?.map(\.id) == [0, 1, 2])
    }

    @Test func an_inline_image_keeps_its_http_reference_tappable() {
        let inline = InlineTextBuilder.make(
            [text("see "), image("diagram", "https://example.com/diagram.png")],
            theme: .system,
            configuration: StreamMarkdownConfiguration(),
            baseFontSize: 17
        )
        #expect(
            inline.links.map(\.url.absoluteString) == ["https://example.com/diagram.png"],
            "an image inside body text must stay actionable"
        )
        #expect(
            InlineTextBuilder.plainText(
                [text("see "), image("diagram", "https://example.com/diagram.png")],
                configuration: StreamMarkdownConfiguration()
            ).contains("diagram")
        )
    }

    @Test func inline_images_with_non_actionable_references_are_not_links() {
        for url in ["file:///tmp/local.png", "diagram.png", "javascript:alert(1)", ""] {
            let inline = InlineTextBuilder.make(
                [image("diagram", url)],
                theme: .system,
                configuration: StreamMarkdownConfiguration(),
                baseFontSize: 17
            )
            #expect(inline.links.isEmpty, "\(url) must not become a link")
        }
        #expect(InlineTextBuilder.externalImageURL("HTTPS://example.com/a.png") != nil)
    }
}
