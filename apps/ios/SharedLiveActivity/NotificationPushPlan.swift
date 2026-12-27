// Content/routing decisions and the exactly-once delivery gate for remote alert
// pushes.
//
// The Notification Service Extension target is not compiled into a unit target,
// so the decisions it makes for one alert live here: which title and body to
// render, whether local routing ids can be attached, and how the content handler
// is called exactly once. `WhaleReinTests` compiles the app module (which
// includes `SharedLiveActivity`), so these decisions are covered without
// building the extension bundle. The extension keeps only OS glue: the mutable
// copy, bundle lookup, `UNNotificationServiceExtension` lifecycle and
// `UNNotificationContent` plumbing. The shared `userInfo` routing keys and the
// final title/body/routing resolution live here so the extension and the app's
// notification router cannot drift apart on the tap identity contract.

import Foundation

/// Local routing ids the extension attaches only when the App Group index knows
/// the route key. The push payload itself never carries a Host or session id.
struct NotificationPushRouting: Equatable, Sendable {
    var hostId: String
    var sessionId: String
    var routeKey: String
}

/// The complete content and routing decision for one valid remote alert push.
struct NotificationPushPlan: Equatable, Sendable {
    /// Locally-known session title, or nil when the extension must use its
    /// generic localized title (privacy switch or missing metadata).
    var title: String?
    /// Extension-catalog key of the generic body for this phase.
    var bodyLocalizationKey: String
    /// Opaque thread identifier that groups alerts from the same session in
    /// Notification Center without exposing any session content.
    var threadIdentifier: String
    /// Routing ids to inject, or nil when the index has no entry for the route.
    var routing: NotificationPushRouting?
}

/// `userInfo` keys shared by the Notification Service Extension (which writes
/// the locally-known routing ids) and the app's notification router (which
/// reads them on a tap). One definition keeps a renamed key from silently
/// breaking the deep link while both sides still compile.
enum NotificationPushUserInfo {
    static let routeKey = "route_key"
    static let hostId = "host_id"
    static let sessionId = "session_id"
    static let phase = "phase"
}

extension NotificationPushRouting {
    /// The routing entries the extension merges into a delivered notification's
    /// `userInfo`.
    var userInfo: [String: String] {
        [
            NotificationPushUserInfo.hostId: hostId,
            NotificationPushUserInfo.sessionId: sessionId,
            NotificationPushUserInfo.routeKey: routeKey,
        ]
    }
}

/// Final title, body and routing entries for one enriched remote alert push.
///
/// The extension only copies these fields onto the mutable notification
/// content; the fallback-title resolution, catalog lookup and routing-entry
/// merge stay testable here.
struct NotificationPushContent: Equatable, Sendable {
    var title: String
    var body: String
    var threadIdentifier: String
    /// Empty when the App Group index had no entry for the payload's route key.
    var routingUserInfo: [String: String]

    /// Merge the routing entries into a delivery's `userInfo`, preserving every
    /// unrelated key the system or sender already put there.
    func applying(to userInfo: [AnyHashable: Any]) -> [AnyHashable: Any] {
        guard !routingUserInfo.isEmpty else { return userInfo }
        var merged = userInfo
        for (key, value) in routingUserInfo {
            merged[key] = value
        }
        return merged
    }
}

extension NotificationPushEnrichment {
    /// Resolve one valid payload into the content and routing plan.
    ///
    /// The privacy switch always wins over metadata. Routing ids stay attached
    /// whenever metadata exists, including in privacy mode, so a tap still
    /// deep-links to the session whose title is hidden.
    static func plan(
        payload: WhalereinPushPayload,
        metadata: NotificationMetadataEntry?,
        hidesTitleOnLockScreen: Bool
    ) -> NotificationPushPlan {
        NotificationPushPlan(
            title: enrichedTitle(
                metadata: metadata,
                hidesTitleOnLockScreen: hidesTitleOnLockScreen
            ),
            bodyLocalizationKey: payload.bodyLocalizationKey,
            threadIdentifier: payload.routeKey,
            routing: metadata.map {
                NotificationPushRouting(
                    hostId: $0.hostId,
                    sessionId: $0.sessionId,
                    routeKey: payload.routeKey
                )
            }
        )
    }
}

extension NotificationPushPlan {
    /// Resolve the final title, localized body and routing entries. The caller
    /// supplies the generic fallback title and the extension-catalog lookup so
    /// this decision stays bundle-free and unit-testable.
    func resolvedContent(
        fallbackTitle: String,
        localize: (String) -> String
    ) -> NotificationPushContent {
        NotificationPushContent(
            title: title ?? fallbackTitle,
            body: localize(bodyLocalizationKey),
            threadIdentifier: threadIdentifier,
            routingUserInfo: routing?.userInfo ?? [:]
        )
    }
}

/// Exactly-once delivery gate for `UNNotificationServiceExtension`.
///
/// `didReceive` starts the gate, remembers the best attempt before enriching it
/// and delivers when done; the system's time-expiry callback calls
/// `deliverBestAttempt()`. The handler runs at most once across both callbacks
/// and is released after delivery so the extension never retains the system's
/// completion handler.
struct NotificationDeliveryGate<Content> {
    private var handler: ((Content) -> Void)?
    private var bestAttempt: Content?
    private var delivered = false

    var hasDelivered: Bool { delivered }

    /// Start a new delivery. One gate instance serves one notification; a fresh
    /// `didReceive` resets it.
    mutating func begin(handler: @escaping (Content) -> Void) {
        self.handler = handler
        bestAttempt = nil
        delivered = false
    }

    /// Remember the content to fall back to when the extension is terminated.
    mutating func remember(_ content: Content) {
        bestAttempt = content
    }

    /// Deliver `content`; only the first call takes effect.
    mutating func deliver(_ content: Content) {
        guard !delivered, let handler else { return }
        delivered = true
        self.handler = nil
        handler(content)
    }

    /// Deliver the remembered best attempt unless a delivery already happened.
    mutating func deliverBestAttempt() {
        guard let bestAttempt else { return }
        deliver(bestAttempt)
    }
}
