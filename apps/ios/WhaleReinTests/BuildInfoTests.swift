// Build-variant metadata and developer watermark mapping.
//
// The tests drive the pure `BuildInfo.make` factory with explicit values so
// they never depend on the running bundle's build settings.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Build info")
struct BuildInfoTests {
    private static func info(
        channel: String? = "dev",
        version: String? = "1.2.3",
        buildNumber: String? = "42",
        commit: String? = "abc1234",
        branch: String? = "main",
        buildTime: String? = "2026-12-18T00:00:00Z"
    ) -> [String: Any] {
        var dictionary: [String: Any] = [:]
        if let channel { dictionary[BuildInfo.Keys.channel] = channel }
        if let version { dictionary[BuildInfo.Keys.version] = version }
        if let buildNumber { dictionary[BuildInfo.Keys.buildNumber] = buildNumber }
        if let commit { dictionary[BuildInfo.Keys.gitCommit] = commit }
        if let branch { dictionary[BuildInfo.Keys.gitBranch] = branch }
        if let buildTime { dictionary[BuildInfo.Keys.buildTime] = buildTime }
        return dictionary
    }

    @Test("known channels parse from the info dictionary")
    func knownChannelsParse() {
        #expect(BuildInfo.Channel.parse("dev") == .dev)
        #expect(BuildInfo.Channel.parse("preview") == .preview)
        #expect(BuildInfo.Channel.parse("prod") == .prod)
        #expect(BuildInfo.Channel.parse("  Preview ") == .preview)
        #expect(BuildInfo.Channel.parse("PROD") == .prod)
    }

    @Test("unknown or missing channels fail closed to prod")
    func unknownChannelsFailClosed() {
        #expect(BuildInfo.Channel.parse(nil) == .prod)
        #expect(BuildInfo.Channel.parse("") == .prod)
        #expect(BuildInfo.Channel.parse("   ") == .prod)
        #expect(BuildInfo.Channel.parse("beta") == .prod)
        #expect(BuildInfo.Channel.parse("$(WHALEREIN_BUILD_CHANNEL)") == .prod)
    }

    @Test("channels expose stable developer-facing labels")
    func channelLabels() {
        #expect(BuildInfo.Channel.dev.displayLabel == "DEV")
        #expect(BuildInfo.Channel.preview.displayLabel == "PREVIEW")
        #expect(BuildInfo.Channel.prod.displayLabel == "PROD")
    }

    @Test("metadata values are read, trimmed, and fall back to unknown")
    func metadataReadingAndFallbacks() {
        let complete = BuildInfo.make(infoDictionary: Self.info(), devToolsEnabled: true)
        #expect(complete.channel == .dev)
        #expect(complete.version == "1.2.3")
        #expect(complete.buildNumber == "42")
        #expect(complete.gitCommit == "abc1234")
        #expect(complete.gitBranch == "main")
        #expect(complete.buildTime == "2026-12-18T00:00:00Z")

        let missing = BuildInfo.make(infoDictionary: [:], devToolsEnabled: false)
        #expect(missing.channel == .prod)
        #expect(missing.version == BuildInfo.unknown)
        #expect(missing.buildNumber == BuildInfo.unknown)
        #expect(missing.gitCommit == BuildInfo.unknown)
        #expect(missing.gitBranch == BuildInfo.unknown)
        #expect(missing.buildTime == BuildInfo.unknown)

        let blank = BuildInfo.make(
            infoDictionary: Self.info(channel: " ", version: "  ", commit: "\n"),
            devToolsEnabled: false
        )
        #expect(blank.channel == .prod)
        #expect(blank.version == BuildInfo.unknown)
        #expect(blank.gitCommit == BuildInfo.unknown)

        let nonString = BuildInfo.make(
            infoDictionary: [
                BuildInfo.Keys.channel: 7,
                BuildInfo.Keys.version: 1.0,
                BuildInfo.Keys.buildNumber: ["42"]
            ],
            devToolsEnabled: false
        )
        #expect(nonString.channel == .prod)
        #expect(nonString.version == BuildInfo.unknown)
        #expect(nonString.buildNumber == BuildInfo.unknown)
    }

    @Test("developer tools flag is the compile-time switch, not the plist")
    func devToolsFlagIsCompileTime() {
        for enabled in [true, false] {
            let info = BuildInfo.make(
                infoDictionary: Self.info(channel: "preview"),
                devToolsEnabled: enabled
            )
            #expect(info.devToolsEnabled == enabled)
            #expect(info.displayLabel == "PREVIEW")
        }
        #expect(BuildInfo.current.devToolsEnabled == BuildInfo.compileTimeDevToolsEnabled)
        #expect(BuildInfo.current.channel == BuildInfo.Channel.parse(
            Bundle.main.infoDictionary?[BuildInfo.Keys.channel] as? String
        ))
        #expect(!BuildInfo.current.version.isEmpty)
        #expect(!BuildInfo.current.buildNumber.isEmpty)
    }
}

@Suite("Environment watermark")
struct EnvironmentWatermarkTests {
    @Test("only non-production cloud environments get a badge")
    func labels() {
        #expect(EnvironmentWatermark.label(for: .staging) == "STAGING")
        #expect(EnvironmentWatermark.label(for: .local) == "LOCAL")
        #expect(EnvironmentWatermark.label(for: .production) == nil)
        #expect(EnvironmentWatermark.label(for: nil) == nil)
    }
}
