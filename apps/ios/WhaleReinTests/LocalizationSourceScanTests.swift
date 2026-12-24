// Localization guardrails for raw literals in app Swift sources.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Localization source scan")
struct LocalizationSourceScanTests {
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

    @Test("app Swift sources contain no raw CJK characters")
    func appSourcesContainNoRawCJK() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let enumerator = try #require(
            FileManager.default.enumerator(
                at: root,
                includingPropertiesForKeys: [.isRegularFileKey],
                options: [.skipsHiddenFiles]
            )
        )
        var violations: [String] = []
        for case let file as URL in enumerator where file.pathExtension == "swift" {
            let source = try String(contentsOf: file, encoding: .utf8)
            for (index, line) in source.components(separatedBy: .newlines).enumerated() {
                if line.unicodeScalars.contains(where: { (0x4E00...0x9FFF).contains($0.value) }) {
                    let relative = file.path.replacingOccurrences(of: root.path + "/", with: "")
                    violations.append("\(relative):\(index + 1): \(line.trimmingCharacters(in: .whitespaces))")
                }
            }
        }
        #expect(
            violations.isEmpty,
            "Raw CJK strings must move to Localizable.xcstrings:\n\(violations.joined(separator: "\n"))"
        )
    }

    @Test("transcript and tool strings localize in both languages")
    func transcriptAndToolStringsAreLocalized() throws {
        let keys: [(L10nKey, String, String)] = [
            (.conversationMessageSelectText, "Select Text", "选择文本"),
            (.conversationWorkCollapse, "Collapse", "收起"),
            (.conversationWorkExpand, "Expand", "展开"),
            (.conversationQuestionWaiting, "Waiting for answer", "等待回答"),
            (.conversationQuestionAnswered, "Answered", "已回答"),
            (.conversationQuestionCancelled, "Cancelled", "已取消"),
            (.conversationQuestionNotSelected, "Not selected", "未选择"),
            (.conversationToolFallback, "Tool", "工具"),
        ]
        for language in ["en", "zh-Hans"] {
            let path = try #require(Bundle.main.path(forResource: language, ofType: "lproj"))
            let bundle = try #require(Bundle(path: path))
            for (key, english, chinese) in keys {
                let expected = language == "en" ? english : chinese
                let actual = bundle.localizedString(forKey: key.rawValue, value: nil, table: nil)
                #expect(actual == expected, "\(language) \(key.rawValue)")
            }
        }
    }

    @Test("Developer environment labels resolve through localized keys")
    func developerEnvironmentLabelsAreLocalized() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let settings = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsView.swift"),
            encoding: .utf8
        )
        // Cloud environment and Standalone CA setup live only in Developer Tools.
        #expect(!settings.contains("ServiceSelectionView("))
        #expect(!settings.contains("settingsAccountEnvironment"))
        let developer = try String(
            contentsOf: root.appendingPathComponent("Debug/DeveloperToolsView.swift"),
            encoding: .utf8
        )
        #expect(developer.contains("ServiceSelectionView("))
        for raw in ["\"Production\"", "\"Staging\"", "\"Local\""] {
            #expect(
                !settings.contains(raw),
                "Settings must not hardcode environment label \(raw); use L10n keys"
            )
        }
        #expect(L10nKey.settingsEnvironmentKey(for: .production) == .serviceCloudProduction)
        #expect(L10nKey.settingsEnvironmentKey(for: .staging) == .serviceCloudStaging)
        #expect(L10nKey.settingsEnvironmentKey(for: .local) == .serviceCloudLocal)
        #expect(L10nKey.settingsEnvironmentKey(for: nil) == .serviceStandalone)
        #expect(L10nKey.settingsEnvironmentKey(for: .production) != .serviceCloudLocal)

        guard let enPath = Bundle.main.path(forResource: "en", ofType: "lproj"),
              let zhPath = Bundle.main.path(forResource: "zh-Hans", ofType: "lproj"),
              let en = Bundle(path: enPath),
              let zh = Bundle(path: zhPath)
        else {
            Issue.record("en/zh-Hans localization bundles missing")
            return
        }
        let environmentKeys: [L10nKey] = [
            .serviceCloudProduction,
            .serviceCloudStaging,
            .serviceCloudLocal,
            .serviceStandalone
        ]
        for key in environmentKeys {
            let english = en.localizedString(forKey: key.rawValue, value: nil, table: nil)
            let chinese = zh.localizedString(forKey: key.rawValue, value: nil, table: nil)
            #expect(!english.isEmpty && english != key.rawValue, "missing en \(key.rawValue)")
            #expect(!chinese.isEmpty && chinese != key.rawValue, "missing zh-Hans \(key.rawValue)")
            #expect(english != chinese, "\(key.rawValue) is not translated for zh-Hans")
        }
    }

    @Test("Service-mode page derives option labels from localized keys")
    func serviceModeLabelsAreLocalized() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let service = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsServiceView.swift"),
            encoding: .utf8
        )
        // Option labels and error text resolve through the key space, not literals.
        #expect(service.contains("option.titleKey.key"), "Service-mode rows must localize option titles")
        #expect(service.contains("code.errorKey"), "Switch errors must map through the generated ErrorCode helper")
        for raw in ["\"Production\"", "\"Staging\"", "\"Local\"", "\"Cloud production\""] {
            #expect(
                !service.contains(raw),
                "SettingsServiceView must not hardcode environment label \(raw); use L10n keys"
            )
        }
        // The private-CA selector stays out of Settings; only Developer Tools has it.
        let settings = try String(
            contentsOf: root.appendingPathComponent("Views/SettingsView.swift"),
            encoding: .utf8
        )
        #expect(!settings.contains("ServiceSelectionView("))
        #expect(
            settings.contains("serviceSelection.activeLabel"),
            "The read-only service-mode row must render the context's localized label"
        )
    }

    @Test("string catalog entries have en and zh-Hans translations")
    func catalogEntriesAreTranslated() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(
            try JSONSerialization.jsonObject(with: data) as? [String: Any],
            "Localizable.xcstrings is not a JSON object"
        )
        let strings = try #require(json["strings"] as? [String: Any])
        var missing: [String] = []
        for (key, raw) in strings {
            // Pure format-string placeholders (e.g. "%@") are their own
            // translation and carry no prose to localize.
            if key.contains("%") { continue }
            guard let entry = raw as? [String: Any] else { continue }
            let localizations = entry["localizations"] as? [String: Any] ?? [:]
            for language in ["en", "zh-Hans"] {
                let loc = localizations[language] as? [String: Any]
                if let unit = loc?["stringUnit"] as? [String: Any] {
                    let value = (unit["value"] as? String ?? "")
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    if value.isEmpty {
                        missing.append("\(key) [\(language)]")
                    }
                } else if let plural = (loc?["variations"] as? [String: Any])?["plural"] as? [String: Any],
                          !plural.isEmpty {
                    for (variant, variantRaw) in plural {
                        let unit = (variantRaw as? [String: Any])?["stringUnit"] as? [String: Any]
                        let value = (unit?["value"] as? String ?? "")
                            .trimmingCharacters(in: .whitespacesAndNewlines)
                        if value.isEmpty {
                            missing.append("\(key) [\(language).\(variant)]")
                        }
                    }
                } else {
                    missing.append("\(key) [\(language)]")
                }
            }
        }
        #expect(
            missing.isEmpty,
            "String catalog entries missing translations:\n\(missing.sorted().joined(separator: "\n"))"
        )
    }

    private func formatSpecifiers(in value: String) -> [String] {
        let characters = Array(value)
        var specs: [String] = []
        var index = 0
        while index < characters.count {
            guard characters[index] == "%" else {
                index += 1
                continue
            }
            if index + 1 < characters.count, characters[index + 1] == "%" {
                index += 2
                continue
            }
            var cursor = index + 1
            while cursor < characters.count,
                  "0123456789$+- #0'.lhLzjtq".contains(characters[cursor]) {
                cursor += 1
            }
            if cursor < characters.count,
               "@dDiuUxXoOfeEgGcCsSpaAF".contains(characters[cursor]) {
                specs.append(String(characters[index...cursor]))
                index = cursor + 1
            } else {
                index += 1
            }
        }
        return specs.sorted()
    }

    private func localizedValues(_ entry: [String: Any], language: String) -> [String] {
        let loc = (entry["localizations"] as? [String: Any])?[language] as? [String: Any] ?? [:]
        var values: [String] = []
        if let unit = loc["stringUnit"] as? [String: Any],
           let value = unit["value"] as? String {
            values.append(value)
        }
        if let variations = loc["variations"] as? [String: Any] {
            for variants in variations.values {
                guard let variants = variants as? [String: Any] else { continue }
                for raw in variants.values {
                    if let unit = (raw as? [String: Any])?["stringUnit"] as? [String: Any] {
                        values.append(unit["value"] as? String ?? "")
                    }
                }
            }
        }
        return values
    }

    @Test("format specifiers and plural forms agree across languages for every L10n key")
    func formatSpecifiersAndPluralsAgree() throws {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        let data = try Data(contentsOf: root.appendingPathComponent("Resources/Localizable.xcstrings"))
        let json = try #require(
            try JSONSerialization.jsonObject(with: data) as? [String: Any],
            "Localizable.xcstrings is not a JSON object"
        )
        let strings = try #require(json["strings"] as? [String: Any])
        var issues: [String] = []
        for key in L10nKey.allCases {
            guard let entry = strings[key.rawValue] as? [String: Any] else {
                issues.append("\(key.rawValue): missing catalog entry")
                continue
            }
            let english = localizedValues(entry, language: "en")
            let chinese = localizedValues(entry, language: "zh-Hans")
            if english.isEmpty || chinese.isEmpty {
                issues.append("\(key.rawValue): en=\(english.count) zh=\(chinese.count) forms")
                continue
            }
            let expected = Set(english.flatMap { formatSpecifiers(in: $0) })
            let actual = Set(chinese.flatMap { formatSpecifiers(in: $0) })
            if expected != actual {
                issues.append("\(key.rawValue): en=\(expected.sorted()) zh=\(actual.sorted())")
            }
            for value in english + chinese
            where Set(formatSpecifiers(in: value)) != expected {
                issues.append(
                    "\(key.rawValue): variant \(value.debugDescription) has "
                        + "\(formatSpecifiers(in: value))"
                )
            }
        }
        #expect(
            issues.isEmpty,
            "Localization format/plural issues:\n\(issues.sorted().joined(separator: "\n"))"
        )
    }
}
