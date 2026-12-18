// Guardrail for the SwiftMath font trim in `project.yml`.
//
// SwiftMath ships twelve math fonts (7.36 MB) and the app only ever renders with
// `MTFontManager.defaultFont`, which is `latinmodern-math`. The app target's
// post-build script deletes the other eleven font/plist pairs, so any future
// code that selects a different font would crash at first render. These tests
// turn that silent failure mode into a failing unit test.

import Foundation
import Testing

@Suite("Math font source scan")
struct MathFontSourceScanTests {
    /// Fonts dropped from the built app; the guard fails if app code names one.
    private static let unusedFonts = [
        "Garamond-Math",
        "LibertinusMath-Regular",
        "xits-math",
        "texgyretermes-math",
        "NotoSansMath-Regular",
        "KpMath-Light",
        "KpMath-Sans",
        "LeteSansMath",
        "Asana-Math",
        "Euler-Math",
        "FiraMath-Regular",
    ]

    /// SwiftMath entry points that would create a font other than the default.
    private static let fontSelectionAPI = [
        "MTFontManager",
        "font(withName:",
        "MathFont.",
    ]

    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    @Test("app sources never select a SwiftMath font other than the default")
    func appSourcesOnlyUseDefaultMathFont() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let enumerator = try #require(
            FileManager.default.enumerator(
                at: root,
                includingPropertiesForKeys: [.isRegularFileKey],
                options: [.skipsHiddenFiles]
            )
        )
        let tokens = (Self.unusedFonts + Self.fontSelectionAPI).map { $0.lowercased() }
        var violations: [String] = []
        for case let file as URL in enumerator where file.pathExtension == "swift" {
            let source = try String(contentsOf: file, encoding: .utf8)
            for (index, line) in source.components(separatedBy: .newlines).enumerated() {
                let lowered = line.lowercased()
                for token in tokens where lowered.contains(token) {
                    let relative = file.path.replacingOccurrences(of: root.path + "/", with: "")
                    violations.append(
                        "\(relative):\(index + 1): \(line.trimmingCharacters(in: .whitespaces))"
                    )
                }
            }
        }
        #expect(
            violations.isEmpty,
            """
            Math renders with SwiftMath's default font (latinmodern-math) only; the \
            app target trims the other eleven fonts in apps/ios/project.yml. If a \
            feature needs another font, add it to that keep-list and to \
            MathFontSourceScanTests:
            \(violations.joined(separator: "\n"))
            """
        )
    }

    @Test("project file keeps only the default SwiftMath font")
    func projectKeepsOnlyDefaultMathFont() throws {
        let appRoot = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let projectURL = appRoot.deletingLastPathComponent().appendingPathComponent("project.yml")
        let project = try String(contentsOf: projectURL, encoding: .utf8)

        #expect(project.contains("Trim unused SwiftMath fonts"), "font trim script missing")
        #expect(project.contains("latinmodern-math.*"), "font trim keep-list missing")
        for font in Self.unusedFonts {
            #expect(!project.contains(font), "project.yml must not keep \(font)")
        }
    }
}
