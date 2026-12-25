// Build-variant metadata.
//
// The channel comes from the generated Info.plist key `WhaleReinBuildChannel`
// (fed by the `WHALEREIN_BUILD_CHANNEL` build setting). Missing, blank or
// unknown values fail closed to `.prod`: metadata that cannot be read must
// never make a product binary look like a development build. `devToolsEnabled`
// is the compile-time `ENABLE_DEV_TOOLS` switch and never a plist value, so a
// Release binary cannot gain developer tools from a mismatched plist.

import Foundation

struct BuildInfo: Equatable, Sendable {
    enum Channel: String, Equatable, Sendable, CaseIterable {
        case dev
        case preview
        case prod

        /// Channel label used by developer-tools chrome instead of "DEBUG".
        var displayLabel: String {
            switch self {
            case .dev: return "DEV"
            case .preview: return "PREVIEW"
            case .prod: return "PROD"
            }
        }

        /// Fail-closed parse: anything that is not a known channel is prod.
        static func parse(_ raw: String?) -> Channel {
            guard let raw else { return .prod }
            let normalized = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            return Channel(rawValue: normalized) ?? .prod
        }
    }

    static let unknown = "unknown"

    enum Keys {
        static let channel = "WhaleReinBuildChannel"
        static let version = "CFBundleShortVersionString"
        static let buildNumber = "CFBundleVersion"
        static let gitCommit = "WhaleReinGitCommit"
        static let gitBranch = "WhaleReinGitBranch"
        static let buildTime = "WhaleReinBuildTime"
    }

    let channel: Channel
    let version: String
    let buildNumber: String
    let gitCommit: String
    let gitBranch: String
    let buildTime: String
    /// True only when the binary was compiled with `ENABLE_DEV_TOOLS`.
    let devToolsEnabled: Bool

    var displayLabel: String { channel.displayLabel }

    /// APNs environment label for this build channel.
    ///
    /// The channel is the single capability gate (never `#if DEBUG`): Debug is
    /// the dev channel and uses the APNs sandbox, while Preview and Release both
    /// talk to the production APNs environment.
    var apnsEnvironment: String {
        switch channel {
        case .dev: return "sandbox"
        case .preview, .prod: return "production"
        }
    }

    static var current: BuildInfo {
        make(
            infoDictionary: Bundle.main.infoDictionary ?? [:],
            devToolsEnabled: compileTimeDevToolsEnabled
        )
    }

    /// The compile-time switch. `Debug` and `Preview` configurations define
    /// `ENABLE_DEV_TOOLS`; `Release` does not.
    static var compileTimeDevToolsEnabled: Bool {
        #if ENABLE_DEV_TOOLS
        true
        #else
        false
        #endif
    }

    /// Pure factory used by tests and `current`: it never touches `Bundle`,
    /// never crashes on missing keys, and substitutes `unknown` for blank or
    /// non-string values.
    static func make(
        infoDictionary: [String: Any],
        devToolsEnabled: Bool
    ) -> BuildInfo {
        BuildInfo(
            channel: Channel.parse(infoDictionary[Keys.channel] as? String),
            version: string(from: infoDictionary[Keys.version]),
            buildNumber: string(from: infoDictionary[Keys.buildNumber]),
            gitCommit: string(from: infoDictionary[Keys.gitCommit]),
            gitBranch: string(from: infoDictionary[Keys.gitBranch]),
            buildTime: string(from: infoDictionary[Keys.buildTime]),
            devToolsEnabled: devToolsEnabled
        )
    }

    private static func string(from value: Any?) -> String {
        guard let text = (value as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !text.isEmpty
        else { return BuildInfo.unknown }
        return text
    }
}
