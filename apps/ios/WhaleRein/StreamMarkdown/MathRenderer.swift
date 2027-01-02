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
    /// Block formula image rendered for an explicit SwiftUI color scheme.
    /// Returning nil means "render the LaTeX source text".
    func image(for latex: String, fontSize: CGFloat, colorScheme: ColorScheme) -> AnyView?
    /// Inline formula image, composited into a `Text` with a baseline offset.
    /// Renderers that only support block formulas inherit the nil default.
    func inlineImage(for latex: String, fontSize: CGFloat, colorScheme: ColorScheme) -> UIImage?
    /// Inline formula image paired with its exact baseline descent for an explicit color scheme.
    func inlineFormula(
        for latex: String,
        fontSize: CGFloat,
        colorScheme: ColorScheme
    ) -> (image: UIImage, descent: CGFloat)?
    /// VoiceOver text for a formula. The raw LaTeX is the required default.
    func accessibilityLabel(for latex: String) -> String
}

extension MathRenderer {
    func inlineImage(for latex: String, fontSize: CGFloat, colorScheme _: ColorScheme) -> UIImage? {
        nil
    }

    func inlineFormula(
        for latex: String,
        fontSize: CGFloat,
        colorScheme: ColorScheme
    ) -> (image: UIImage, descent: CGFloat)? {
        guard let image = inlineImage(for: latex, fontSize: fontSize, colorScheme: colorScheme) else {
            return nil
        }
        return (image, image.size.height * 0.22)
    }

    func image(for latex: String, fontSize: CGFloat, colorScheme: ColorScheme) -> AnyView? {
        guard let image = inlineImage(for: latex, fontSize: fontSize, colorScheme: colorScheme) else {
            return nil
        }
        return AnyView(Image(uiImage: image))
    }

    func accessibilityLabel(for latex: String) -> String { latex }

    func image(for latex: String, fontSize: CGFloat) -> AnyView? {
        image(for: latex, fontSize: fontSize, colorScheme: Self.defaultColorScheme)
    }

    func inlineImage(for latex: String, fontSize: CGFloat) -> UIImage? {
        inlineImage(for: latex, fontSize: fontSize, colorScheme: Self.defaultColorScheme)
    }

    func inlineFormula(for latex: String, fontSize: CGFloat) -> (image: UIImage, descent: CGFloat)? {
        inlineFormula(for: latex, fontSize: fontSize, colorScheme: Self.defaultColorScheme)
    }

    private static var defaultColorScheme: ColorScheme {
        #if canImport(UIKit)
        UITraitCollection.current.userInterfaceStyle == .dark ? .dark : .light
        #else
        .light
        #endif
    }
}

/// SwiftMath-backed renderer.
///
/// Layout is cached per `(latex, font size, display mode, appearance)` so
/// Dynamic Type changes and light/dark switches both get exact entries; the
/// cache is bounded so a long streaming session cannot grow it without limit.
final class SwiftMathRenderer: MathRenderer {
    /// Process-wide shared instance so repeated SwiftUI `body` evaluations
    /// reuse the bounded `NSCache` instead of discarding it on every render.
    static let shared = SwiftMathRenderer()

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

    private final class CachedFormula: NSObject {
        let image: UIImage
        let descent: CGFloat
        init(image: UIImage, descent: CGFloat) {
            self.image = image
            self.descent = descent
        }
    }

    private let cacheLimit: Int
    private var cache: [NSString: CachedFormula] = [:]
    /// Keys from least to most recently used; bounded by `cacheLimit`.
    private var order: [NSString] = []
    private let lock = NSLock()
    private var renders = 0

    init(cacheLimit: Int = 96) {
        self.cacheLimit = max(1, cacheLimit)
    }

    func accessibilityLabel(for latex: String) -> String { latex }

    func image(for latex: String, fontSize: CGFloat, colorScheme: ColorScheme) -> AnyView? {
        guard let entry = renderedFormula(
            for: latex,
            fontSize: fontSize,
            mode: .block,
            colorScheme: colorScheme
        ) else {
            return nil
        }
        return AnyView(
            Image(uiImage: entry.image)
                .accessibilityLabel(Text(verbatim: accessibilityLabel(for: latex)))
        )
    }

    func inlineImage(for latex: String, fontSize: CGFloat, colorScheme: ColorScheme) -> UIImage? {
        renderedFormula(for: latex, fontSize: fontSize, mode: .inline, colorScheme: colorScheme)?.image
    }

    func inlineFormula(
        for latex: String,
        fontSize: CGFloat,
        colorScheme: ColorScheme
    ) -> (image: UIImage, descent: CGFloat)? {
        guard let entry = renderedFormula(
            for: latex,
            fontSize: fontSize,
            mode: .inline,
            colorScheme: colorScheme
        ) else {
            return nil
        }
        return (entry.image, entry.descent)
    }

    /// Drops every cached formula bitmap. Called on identity reset, sign-out,
    /// revocation and instance switch so previous-identity LaTeX cannot survive
    /// in memory across accounts or instances.
    func purgeAll() {
        lock.lock()
        defer { lock.unlock() }
        cache.removeAll()
        order.removeAll()
    }

    /// Test/diagnostic hooks: how many entries are live and how often the
    /// typesetter actually ran (a cache hit does not increment `renders`).
    func cachedImageCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return cache.count
    }

    func renderCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return renders
    }

    private func renderedFormula(
        for latex: String,
        fontSize: CGFloat,
        mode: Mode,
        colorScheme: ColorScheme
    ) -> CachedFormula? {
        let source = latex.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !source.isEmpty, fontSize > 0 else { return nil }
        let key = cacheKey(source, fontSize: fontSize, mode: mode, colorScheme: colorScheme)
        if let cached = cachedEntry(for: key) {
            return cached
        }
        #if canImport(SwiftMath)
        let textColor = resolvedLabelColor(for: colorScheme)
        var renderer = MathImage(
            latex: source,
            fontSize: fontSize,
            textColor: textColor,
            labelMode: mode == .block ? .display : .text,
            textAlignment: mode == .block ? .center : .left
        )
        let (error, image, layoutInfo) = renderer.asImage()
        guard error == nil, let image else { return nil }
        let descent = layoutInfo?.descent ?? (image.size.height * 0.22)
        let entry = CachedFormula(image: image, descent: descent)
        store(entry, for: key)
        return entry
        #else
        return nil
        #endif
    }

    /// Returns a live entry and marks it most recently used.
    private func cachedEntry(for key: NSString) -> CachedFormula? {
        lock.lock()
        defer { lock.unlock() }
        guard let entry = cache[key] else { return nil }
        if let index = order.firstIndex(of: key) {
            order.remove(at: index)
        }
        order.append(key)
        return entry
    }

    /// Stores one freshly rendered entry, evicting the least recently used
    /// entry when the bounded cache is full.
    private func store(_ entry: CachedFormula, for key: NSString) {
        lock.lock()
        defer { lock.unlock() }
        if cache[key] == nil {
            if order.count >= cacheLimit, !order.isEmpty {
                let evicted = order.removeFirst()
                cache.removeValue(forKey: evicted)
            }
            order.append(key)
        } else if let index = order.firstIndex(of: key) {
            order.remove(at: index)
            order.append(key)
        }
        cache[key] = entry
        renders += 1
    }

    private func cacheKey(
        _ latex: String,
        fontSize: CGFloat,
        mode: Mode,
        colorScheme: ColorScheme
    ) -> NSString {
        // The image rasterises the resolved label colour for the active
        // SwiftUI color scheme, so light and dark appearances must not share
        // an entry even when `UITraitCollection.current` has not changed.
        let appearance: Int
        #if canImport(UIKit)
        appearance = userInterfaceStyle(for: colorScheme).rawValue
        #else
        appearance = colorScheme == .dark ? 2 : 1
        #endif
        return "\(mode.rawValue)|\(fontSize)|\(appearance)|\(latex)" as NSString
    }

    #if canImport(UIKit)
    private func userInterfaceStyle(for colorScheme: ColorScheme) -> UIUserInterfaceStyle {
        switch colorScheme {
        case .dark: return .dark
        case .light: return .light
        @unknown default: return .light
        }
    }

    private func resolvedLabelColor(for colorScheme: ColorScheme) -> UIColor {
        UIColor.label.resolvedColor(
            with: UITraitCollection(userInterfaceStyle: userInterfaceStyle(for: colorScheme))
        )
    }
    #endif
}
