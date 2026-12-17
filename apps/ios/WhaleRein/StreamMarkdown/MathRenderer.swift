// Formula rendering seam.
//
// The component never depends on a specific LaTeX engine: hosts inject a
// `MathRenderer`, and `StreamMarkdownConfiguration.mathRenderer == nil` (or a
// renderer returning nil) degrades to monospaced source text. `SwiftMathRenderer`
// is the bundled SwiftMath-backed implementation, compiled behind
// `#if canImport(SwiftMath)` so a checkout without the package still builds.

import SwiftUI
import WhaleReinMobile

#if canImport(SwiftMath)
import SwiftMath
#endif

protocol MathRenderer {
    /// Block formula image. Returning nil means "render the LaTeX source text".
    func image(for latex: String, fontSize: CGFloat) -> AnyView?
    /// Inline formula image, composited into a `Text` with a baseline offset.
    /// Renderers that only support block formulas inherit the nil default.
    func inlineImage(for latex: String, fontSize: CGFloat) -> UIImage?
    /// VoiceOver text for a formula. The raw LaTeX is the required default.
    func accessibilityLabel(for latex: String) -> String
}

extension MathRenderer {
    func inlineImage(for latex: String, fontSize: CGFloat) -> UIImage? { nil }

    func accessibilityLabel(for latex: String) -> String { latex }

    func image(for latex: String, fontSize: CGFloat) -> AnyView? {
        guard let image = inlineImage(for: latex, fontSize: fontSize) else { return nil }
        return AnyView(Image(uiImage: image))
    }
}

/// SwiftMath-backed renderer.
///
/// Layout is cached per `(latex, font size, display mode, appearance)` so
/// Dynamic Type changes and light/dark switches both get exact entries; the
/// cache is bounded so a long streaming session cannot grow it without limit.
final class SwiftMathRenderer: MathRenderer {
    /// Whether this build actually links SwiftMath.
    static let isAvailable: Bool = {
        #if canImport(SwiftMath)
        return true
        #else
        return false
        #endif
    }()

    private enum Mode: String {
        case block
        case inline
    }

    private let cache = NSCache<NSString, UIImage>()
    private let lock = NSLock()
    private var cachedCount = 0
    private var renders = 0

    init(cacheLimit: Int = 96) {
        cache.countLimit = max(1, cacheLimit)
    }

    func accessibilityLabel(for latex: String) -> String { latex }

    func image(for latex: String, fontSize: CGFloat) -> AnyView? {
        guard let image = renderedImage(for: latex, fontSize: fontSize, mode: .block) else {
            return nil
        }
        return AnyView(
            Image(uiImage: image)
                .accessibilityLabel(Text(verbatim: accessibilityLabel(for: latex)))
        )
    }

    func inlineImage(for latex: String, fontSize: CGFloat) -> UIImage? {
        renderedImage(for: latex, fontSize: fontSize, mode: .inline)
    }

    /// Test/diagnostic hooks: how many entries are live and how often the
    /// typesetter actually ran (a cache hit does not increment `renders`).
    func cachedImageCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return cachedCount
    }

    func renderCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return renders
    }

    private func renderedImage(for latex: String, fontSize: CGFloat, mode: Mode) -> UIImage? {
        let source = latex.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !source.isEmpty, fontSize > 0 else { return nil }
        let key = cacheKey(source, fontSize: fontSize, mode: mode)
        if let cached = cache.object(forKey: key) {
            return cached
        }
        #if canImport(SwiftMath)
        var renderer = MathImage(
            latex: source,
            fontSize: fontSize,
            textColor: .label,
            labelMode: mode == .block ? .display : .text,
            textAlignment: mode == .block ? .center : .left
        )
        let (error, image, _) = renderer.asImage()
        guard error == nil, let image else { return nil }
        lock.lock()
        cachedCount += 1
        renders += 1
        lock.unlock()
        cache.setObject(image, forKey: key)
        return image
        #else
        return nil
        #endif
    }

    private func cacheKey(_ latex: String, fontSize: CGFloat, mode: Mode) -> NSString {
        // The image rasterises the current label colour, so light and dark
        // appearances must not share an entry.
        #if canImport(UIKit)
        let appearance = UITraitCollection.current.userInterfaceStyle.rawValue
        #else
        let appearance = 0
        #endif
        return "\(mode.rawValue)|\(fontSize)|\(appearance)|\(latex)" as NSString
    }
}
