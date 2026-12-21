// Shared deterministic fixture values for the golden-snapshot suites.
//
// Owned by `infra-ios`; bucket agents may read these values and add
// bucket-specific builders in `Support/Fixtures_<bucket>.swift`. Nothing here
// may read the wall clock, the system locale or the system random generator:
// snapshots must be reproducible across machines and days.
//
// The fixed clock is 2026-01-01T00:00:00Z. `FixedEnvironment` bundles the locale,
// calendar and timezone that `SnapshotHarness` injects into every rendered view.

import Foundation

#if canImport(UIKit)
    import UIKit
#endif

@testable import WhaleRein

enum SnapshotFixtures {
    /// The reference instant for every fixture timestamp: 2026-01-01T00:00:00Z.
    static let fixedNowISO8601 = "2026-01-01T00:00:00Z"

    /// The reference instant as a `Date`.
    static let fixedNow: Date = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        formatter.timeZone = TimeZone(identifier: "UTC")!
        guard let date = formatter.date(from: fixedNowISO8601) else {
            preconditionFailure("invalid fixed snapshot date")
        }
        return date
    }()

    static let locale = Locale(identifier: "en_US")
    static let timeZone = TimeZone(identifier: "UTC")!
    static let calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.locale = locale
        calendar.timeZone = timeZone
        calendar.firstWeekday = 1
        return calendar
    }()

    static let environment = FixedEnvironment(
        locale: locale, calendar: calendar, timeZone: timeZone
    )

    /// Stable UUIDs for fixtures that need identities. Indexes are stable across
    /// runs; never derive them from `UUID()`.
    static func uuid(_ index: Int) -> UUID {
        let safeIndex = max(0, index)
        let value = String(format: "00000000-0000-4000-8000-%012d", safeIndex)
        guard let uuid = UUID(uuidString: value) else {
            preconditionFailure("invalid fixture UUID")
        }
        return uuid
    }

    static let sampleHostId = "host-travel-laptop"
    static let sampleSessionId = "session-fixture-1"
    static let sampleAgentCount = 2

    /// Fixed build metadata for Developer Tools and Settings snapshots. The live
    /// `BuildInfo` reads the generated Info.plist, which changes on every build.
    static let buildInfo = BuildInfo.make(
        infoDictionary: [
            BuildInfo.Keys.channel: BuildInfo.Channel.dev.rawValue,
            BuildInfo.Keys.version: "0.1.0",
            BuildInfo.Keys.buildNumber: "1",
            BuildInfo.Keys.gitCommit: "f7889515",
            BuildInfo.Keys.gitBranch: "codex/client-golden-snapshots",
            BuildInfo.Keys.buildTime: fixedNowISO8601,
        ],
        devToolsEnabled: true
    )

    static let sampleShortText = "Summarize the failing tests in this workspace."
    static let sampleLongText = """
        Review the changes in the client bridge and explain which call sites \
        can observe a stale snapshot after a reconnection. Include the ordering \
        guarantee that prevents a late delta from a previous watch from being \
        applied to the new conversation.
        """
    static let sampleTimestampText = "2026-01-01 00:00"

    struct FixedEnvironment {
        let locale: Locale
        let calendar: Calendar
        let timeZone: TimeZone
    }
}
