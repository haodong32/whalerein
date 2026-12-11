// Zero-dependency syntax highlighting for the built-in code reader.
//
// Tokens are colored with system semantic colors so light/dark mode and
// increased contrast follow the OS. Results are cached with a bounded LRU.

import Foundation
import SwiftUI

enum CodeHighlighter {
    private struct Cache {
        var order: [String] = []
        var values: [String: AttributedString] = [:]
        let limit = 160
    }
    private static let lock = NSLock()
    private static var cache = Cache()

    static func highlight(_ code: String, language: String?) -> AttributedString {
        let key = "\(language ?? "")\u{1F}\(code)"
        lock.lock()
        if let cached = cache.values[key] {
            cache.order.removeAll { $0 == key }
            cache.order.append(key)
            lock.unlock()
            return cached
        }
        lock.unlock()

        let attributed = make(code, language: language)
        lock.lock()
        cache.values[key] = attributed
        cache.order.append(key)
        while cache.order.count > cache.limit {
            let oldest = cache.order.removeFirst()
            cache.values.removeValue(forKey: oldest)
        }
        lock.unlock()
        return attributed
    }

    static func supported(_ language: String?) -> Bool {
        guard let language else { return true }
        return keywords[language.lowercased()] != nil
    }

    private static func make(_ code: String, language: String?) -> AttributedString {
        var result = AttributedString(code)
        result.font = .system(.callout, design: .monospaced)
        result.foregroundColor = Color(.label)
        guard let regex = tokenRegex(for: language) else { return result }
        let full = code as NSString
        let matches = regex.matches(in: code, range: NSRange(location: 0, length: full.length))
        for match in matches where match.range.length > 0 {
            let token = full.substring(with: match.range)
            guard let color = color(for: token, language: language),
                  let stringRange = Range(match.range, in: code),
                  let lower = AttributedString.Index(stringRange.lowerBound, within: result),
                  let upper = AttributedString.Index(stringRange.upperBound, within: result)
            else { continue }
            result[lower..<upper].foregroundColor = color
        }
        return result
    }

    private static let keywords: [String: Set<String>] = [
        "swift": ["actor", "as", "associatedtype", "async", "await", "break", "case", "catch", "class", "continue", "default", "defer", "deinit", "do", "else", "enum", "extension", "fallthrough", "false", "fileprivate", "for", "func", "guard", "if", "import", "in", "indirect", "init", "inout", "internal", "is", "let", "nil", "open", "operator", "private", "protocol", "public", "repeat", "rethrows", "return", "self", "static", "struct", "subscript", "super", "switch", "throw", "throws", "true", "try", "typealias", "var", "where", "while"],
        "rust": ["as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while"],
        "typescript": ["as", "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for", "from", "function", "if", "implements", "import", "in", "instanceof", "interface", "let", "new", "null", "private", "protected", "public", "readonly", "return", "static", "super", "switch", "this", "throw", "true", "try", "type", "typeof", "undefined", "var", "void", "while"],
        "javascript": ["async", "await", "break", "case", "catch", "class", "const", "continue", "default", "delete", "do", "else", "export", "extends", "false", "finally", "for", "from", "function", "if", "import", "in", "instanceof", "let", "new", "null", "return", "static", "super", "switch", "this", "throw", "true", "try", "typeof", "undefined", "var", "void", "while"],
        "python": ["and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True", "try", "while", "with", "yield"],
        "go": ["break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "false", "for", "func", "go", "goto", "if", "import", "interface", "map", "nil", "package", "range", "return", "select", "struct", "switch", "true", "type", "var"],
        "json": ["true", "false", "null"],
        "toml": ["true", "false"],
        "bash": ["case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in", "local", "readonly", "return", "select", "then", "until", "while"],
        "sql": ["ADD", "ALL", "ALTER", "AND", "AS", "ASC", "BEGIN", "BY", "CASE", "COMMIT", "CREATE", "DELETE", "DESC", "DISTINCT", "DROP", "ELSE", "END", "EXISTS", "FROM", "GROUP", "HAVING", "IN", "INDEX", "INSERT", "INTO", "JOIN", "LEFT", "LIMIT", "NOT", "NULL", "ON", "OR", "ORDER", "PRIMARY", "RIGHT", "ROLLBACK", "SELECT", "SET", "TABLE", "THEN", "UNION", "UPDATE", "VALUES", "WHEN", "WHERE"],
        "diff": [],
        "log": [],
    ]

    private static func keywordSet(_ language: String?) -> Set<String>? {
        guard let language else { return nil }
        let id = language.lowercased()
        return keywords[id] ?? keywords[aliases[id] ?? id]
    }

    private static let aliases: [String: String] = [
        "ts": "typescript", "tsx": "typescript", "js": "javascript", "jsx": "javascript",
        "py": "python", "rs": "rust", "sh": "bash", "shell": "bash", "zsh": "bash",
        "yml": "yaml", "md": "markdown",
    ]

    private static func tokenRegex(for language: String?) -> NSRegularExpression? {
        let keywords = keywordSet(language).map { Array($0).sorted().joined(separator: "|") } ?? "$^"
        var pattern = "(?m)(//[^\\n]*|/\\*[\\s\\S]*?\\*/|#[^\\n]*|\"(?:\\\\.|[^\"\\\\])*\"|'(?:\\\\.|[^'\\\\])*'|`(?:\\\\.|[^`\\\\])*`|\\b(?:\(keywords))\\b|\\b\\d+(?:\\.\\d+)?\\b)"
        if language?.lowercased() == "diff" {
            pattern = "(?m)^(?:\\+[^\\n]*|-[^\\n]*|@@[^\\n]*)"
        }
        return try? NSRegularExpression(pattern: pattern)
    }

    private static func color(for token: String, language: String?) -> Color? {
        if language?.lowercased() == "diff" {
            if token.hasPrefix("+") { return Color(.systemGreen) }
            if token.hasPrefix("-") { return Color(.systemRed) }
            return Color(.systemTeal)
        }
        if token.hasPrefix("//") || token.hasPrefix("/*") || token.hasPrefix("#") {
            return .secondary
        }
        if token.hasPrefix("\"") || token.hasPrefix("'") || token.hasPrefix("`") {
            return Color(.systemRed)
        }
        if token.first?.isNumber == true {
            return Color(.systemBlue)
        }
        if token.first?.isUppercase == true {
            return Color(.systemTeal)
        }
        return Color(.systemPink)
    }
}