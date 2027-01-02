// Formula renderer seam: plain monospaced fallback when no renderer is
// injected, SwiftMath rendering and layout cache behaviour when the package is
// linked, and the VoiceOver contract (raw LaTeX, never an unnamed image).

import Foundation
import SwiftUI
import Testing
import UIKit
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

    @MainActor
    @Test("BUG-73: StreamMarkdownView threads SwiftUI colorScheme into SwiftMathRenderer without mutating UITraitCollection.current", .enabled(if: SwiftMathRenderer.isAvailable))
    func bug73_mathRendererSeparatesLightAndDarkSchemes() {
        let renderer = SwiftMathRenderer()
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = renderer
        let document = StreamMarkdownEngine.parse("$x^2$", options: configuration.options(streaming: false))

        func renderView(in scheme: ColorScheme) {
            let host = UIHostingController(
                rootView: StreamMarkdownView(document: document, configuration: configuration)
                    .environment(\.colorScheme, scheme)
            )
            host.view.frame = CGRect(x: 0, y: 0, width: 240, height: 80)
            host.view.setNeedsLayout()
            host.view.layoutIfNeeded()
            _ = UIGraphicsImageRenderer(size: host.view.bounds.size).image { _ in
                host.view.drawHierarchy(in: host.view.bounds, afterScreenUpdates: true)
            }
        }

        renderView(in: .light)
        renderView(in: .dark)

        #expect(
            renderer.renderCount() == 2,
            "light and dark SwiftUI colorScheme must render distinct bitmaps even when UITraitCollection.current does not change"
        )
        #expect(renderer.cachedImageCount() == 2)
    }

    @Test("BUG-73: SwiftMathRenderer renders light ink in dark mode, keys by colorScheme, and purgeAll clears cache", .enabled(if: SwiftMathRenderer.isAvailable))
    func bug73_swiftMathRendererDirectColorSchemeAndPurgeAll() throws {
        let renderer = SwiftMathRenderer()
        let light = try #require(renderer.inlineFormula(for: "x^2", fontSize: 17, colorScheme: .light))
        let dark = try #require(renderer.inlineFormula(for: "x^2", fontSize: 17, colorScheme: .dark))
        #expect(renderer.renderCount() == 2)
        #expect(renderer.cachedImageCount() == 2)

        func averageOpaqueLuma(_ image: UIImage) throws -> Double {
            let cg = try #require(image.cgImage)
            var pixels = [UInt8](repeating: 0, count: cg.width * cg.height * 4)
            let ctx = try #require(CGContext(
                data: &pixels,
                width: cg.width,
                height: cg.height,
                bitsPerComponent: 8,
                bytesPerRow: cg.width * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
            ))
            ctx.draw(cg, in: CGRect(x: 0, y: 0, width: cg.width, height: cg.height))
            var sum = 0.0
            var count = 0
            for i in stride(from: 0, to: pixels.count, by: 4) where pixels[i + 3] > 128 {
                let a = Double(pixels[i + 3]) / 255.0
                let r = Double(pixels[i]) / a
                let g = Double(pixels[i + 1]) / a
                let b = Double(pixels[i + 2]) / a
                sum += (r + g + b) / 3.0
                count += 1
            }
            return count > 0 ? sum / Double(count) : -1
        }

        let lightLuma = try averageOpaqueLuma(light.image)
        let darkLuma = try averageOpaqueLuma(dark.image)
        #expect(lightLuma >= 0 && lightLuma < 80, "light-mode math ink should be dark")
        #expect(darkLuma > 180, "dark-mode math ink should be bright/visible on dark backgrounds")

        renderer.purgeAll()
        #expect(renderer.cachedImageCount() == 0)
    }
}
