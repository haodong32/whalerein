// Parsing and enrichment of remote alert pushes (Phase 2 §1.5).
//
// The Cloud push gateway sends only a desensitized phase enum and two opaque
// ids. The App's Notification Service Extension reads the local App Group
// metadata index to restore a display title; when the index has no entry (or
// the user hides titles on the Lock Screen) it falls back to the extension's
// own generic localized copy.
//
// This file is compiled into the app, the widget-adjacent shared module and the
// extension target. It must not import `WhaleReinMobile` (the binding can never
// be linked into an extension) and it must never log a payload value.

import Foundation

/// The only session facts a remote alert push carries.
struct WhalereinPushPayload: Equatable, Sendable {
    /// Dictionary key of the app-specific payload section.
    static let dictionaryKey = "whalerein"
    /// Payload schema version this client understands.
    static let supportedVersion = 1
    /// Length of a route key / event id.
    static let identifierLength = 32

    let routeKey: String
    let eventId: String
    let phase: SessionActivityPhaseValue

    /// Whether `value` is a fixed-length lowercase hexadecimal id.
    static func isValidIdentifier(_ value: String) -> Bool {
        guard value.count == identifierLength else { return false }
        return value.unicodeScalars.allSatisfy { scalar in
            (scalar.value >= 48 && scalar.value <= 57) || (scalar.value >= 97 && scalar.value <= 102)
        }
    }

    /// Parse a delivered notification's `userInfo`.
    ///
    /// Returns `nil` for a missing, foreign or malformed section: the extension
    /// then leaves the system content untouched instead of inventing a title.
    static func parse(userInfo: [AnyHashable: Any]) -> WhalereinPushPayload? {
        guard let section = userInfo[dictionaryKey] as? [String: Any] else { return nil }
        guard let version = section["v"] as? Int, version == supportedVersion else { return nil }
        guard let routeKey = section["route_key"] as? String,
              isValidIdentifier(routeKey),
              let eventId = section["event_id"] as? String,
              isValidIdentifier(eventId),
              let rawPhase = section["phase"] as? String,
              let phase = SessionActivityPhaseValue(rawValue: rawPhase)
        else {
            return nil
        }
        return WhalereinPushPayload(routeKey: routeKey, eventId: eventId, phase: phase)
    }

    /// Localization key of the generic body for this phase.
    var bodyLocalizationKey: String {
        switch phase {
        case .awaitingApproval: return "PUSH_APPROVAL_REQUIRED_BODY"
        case .awaitingQuestion: return "PUSH_QUESTION_BODY"
        case .completed: return "PUSH_COMPLETED_BODY"
        case .failed: return "PUSH_FAILED_BODY"
        case .running: return "PUSH_FALLBACK_BODY"
        }
    }
}

/// Pure title decision shared by the extension and its unit tests.
///
/// The caller supplies the resolved generic title so this helper never depends
/// on a bundle or locale.
enum NotificationPushEnrichment {
    /// Enriched title, or `nil` when the generic localized title must be used.
    ///
    /// `hidesTitleOnLockScreen` is the user's local privacy switch: it always
    /// wins over a metadata hit so a session title can never appear on the Lock
    /// Screen after the user turned privacy on.
    static func enrichedTitle(
        metadata: NotificationMetadataEntry?,
        hidesTitleOnLockScreen: Bool
    ) -> String? {
        guard !hidesTitleOnLockScreen else { return nil }
        guard let title = metadata?.title.trimmingCharacters(in: .whitespacesAndNewlines),
              !title.isEmpty
        else {
            return nil
        }
        return title
    }
}

/// Channel-scoped App Group resolution shared by the app and the extension.
///
/// The extension cannot read the app's `BuildInfo` (that type lives in the app
/// target), so it resolves the channel from the extension's own Info.plist.
enum WhaleReinAppGroup {
    /// Development and production channel App Group.
    static let standard = "group.com.whalerein.ios"
    /// Preview channel App Group, isolated so a channel switch never reuses it.
    static let preview = "group.com.whalerein.ios.preview"

    /// Resolve the App Group for a raw build channel label.
    ///
    /// Anything unknown or missing fails closed to the standard group, matching
    /// `BuildInfo.Channel.parse`'s prod fallback.
    static func identifier(forChannel raw: String?) -> String {
        let normalized = raw?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        return normalized == "preview" ? preview : standard
    }

    /// The App Group container chosen for this process, if entitled.
    static func containerURL(forChannel raw: String?, fileManager: FileManager = .default) -> URL? {
        fileManager.containerURL(
            forSecurityApplicationGroupIdentifier: identifier(forChannel: raw)
        )
    }
}
