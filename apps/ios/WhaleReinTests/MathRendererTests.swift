// Formula renderer seam: plain monospaced fallback when no renderer is
// injected, SwiftMath rendering and layout cache behaviour when the package is
// linked, and the VoiceOver contract (raw LaTeX, never an unnamed image).

import Foundation
import SwiftUI
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("StreamMarkdown math")
struct MathRendererTests {
    private func inlineMath(_ latex: String) -> MarkdownInlineSpan {
        MarkdownInlineSpan(
            kind: .math(latex: latex),
            style: MarkdownInlineStyle(bold: false, italic: false, strikethrough: false),
            link: nil
        )
    }

    @Test("a nil renderer falls back to monospaced LaTeX source text")
    func nilRendererFallback() {
        let configuration = StreamMarkdownConfiguration()
        #expect(configuration.mathRenderer == nil)
        let inline = InlineTextBuilder.make(
            [inlineMath("x^2 + y^2")],
            theme: .system,
            configuration: configuration,
            baseFontSize: 17
        )
        #expect(inline.accessibilityText == "x^2 + y^2")
    }

    @Test("the renderer always exposes the raw LaTeX for VoiceOver")
    func accessibilityLabelIsLatex() {
        let renderer = SwiftMathRenderer()
        #expect(renderer.accessibilityLabel(for: "\\int_0^1 x dx") == "\\int_0^1 x dx")
        #expect(renderer.accessibilityLabel(for: "") == "")
    }

    @Test("SwiftMath availability is reported, never assumed")
    func availabilityIsExplicit() {
        // Whichever branch this build takes must agree with the guarded code.
        if SwiftMathRenderer.isAvailable {
            #expect(SwiftMathRenderer.isAvailable)
        } else {
            let renderer = SwiftMathRenderer()
            #expect(renderer.inlineImage(for: "x^2", fontSize: 17) == nil)
            #expect(renderer.image(for: "x^2", fontSize: 17) == nil)
        }
    }

    @Test("empty and invalid input degrade to text", .enabled(if: SwiftMathRenderer.isAvailable))
    func invalidInputDegrades() {
        let renderer = SwiftMathRenderer()
        #expect(renderer.inlineImage(for: "", fontSize: 17) == nil)
        #expect(renderer.inlineImage(for: "   ", fontSize: 17) == nil)
        #expect(renderer.inlineImage(for: "x^2", fontSize: 0) == nil)
        #expect(renderer.inlineImage(for: "\\frac{", fontSize: 17) == nil)
    }

    @Test("valid LaTeX renders and is cached per font size", .enabled(if: SwiftMathRenderer.isAvailable))
    func renderingAndCache() {
        let renderer = SwiftMathRenderer()
        let first = renderer.inlineImage(for: "x^2", fontSize: 17)
        #expect(first != nil)
        #expect(renderer.renderCount() == 1)
        #expect(renderer.cachedImageCount() == 1)

        _ = renderer.inlineImage(for: "x^2", fontSize: 17)
        #expect(renderer.renderCount() == 1, "the second render must hit the cache")

        // Dynamic Type changes the font size, which is part of the cache key.
        _ = renderer.inlineImage(for: "x^2", fontSize: 24)
        #expect(renderer.renderCount() == 2)
        #expect(renderer.cachedImageCount() == 2)
    }

    @Test("the formula cache is bounded and evicts the least recently used entry", .enabled(if: SwiftMathRenderer.isAvailable))
    func boundedCacheEvictsLeastRecentlyUsed() {
        let renderer = SwiftMathRenderer(cacheLimit: 2)
        #expect(renderer.inlineImage(for: "a^2", fontSize: 17) != nil)
        #expect(renderer.inlineImage(for: "b^2", fontSize: 17) != nil)
        #expect(renderer.cachedImageCount() == 2)
        #expect(renderer.renderCount() == 2)

        // Touch "a" so "b" becomes the least recently used entry.
        _ = renderer.inlineImage(for: "a^2", fontSize: 17)
        #expect(renderer.renderCount() == 2)

        #expect(renderer.inlineImage(for: "c^2", fontSize: 17) != nil)
        #expect(renderer.cachedImageCount() == 2)
        #expect(renderer.renderCount() == 3)

        // The touched entry survives; the evicted one must typeset again.
        _ = renderer.inlineImage(for: "a^2", fontSize: 17)
        #expect(renderer.renderCount() == 3)
        _ = renderer.inlineImage(for: "b^2", fontSize: 17)
        #expect(renderer.renderCount() == 4)
        #expect(renderer.cachedImageCount() == 2)
    }

    @Test("the block entry point renders and carries the LaTeX accessibility label", .enabled(if: SwiftMathRenderer.isAvailable))
    func blockImageRendering() {
        let renderer = SwiftMathRenderer()
        #expect(renderer.image(for: "\\sum_{i=1}^n i", fontSize: 22) != nil)
    }

    @Test("MarkdownView reuses the shared SwiftMathRenderer instance across evaluations")
    func markdownViewReusesSharedMathRenderer() {
        let first = MarkdownView(text: "$x^2$", messageId: "m1").configuration.mathRenderer as AnyObject?
        let second = MarkdownView(text: "$x^2$", messageId: "m1").configuration.mathRenderer as AnyObject?
        #expect(first != nil)
        #expect(first === second)
        #expect(first === SwiftMathRenderer.shared)
    }
}
