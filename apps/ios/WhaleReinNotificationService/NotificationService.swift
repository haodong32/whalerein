// Notification Service Extension entry point (Phase 2 §1.5).
//
// The Cloud push gateway sends `mutable-content: 1` alert pushes that carry only
// a desensitized phase enum plus two opaque ids. This extension restores the
// locally-known session title from the App Group metadata index (written by the
// app), or falls back to its own generic localized copy. It must finish within
// the system's short budget and call the content handler exactly once.
//
// Privacy: no payload value is ever logged, and no title leaves the device. A
// malformed payload leaves the system content untouched.
//
// This target compiles `SharedLiveActivity` sources; it deliberately does not
// link `WhaleReinMobile`.

import Foundation
import UserNotifications

final class NotificationService: UNNotificationServiceExtension {
    /// Resolved once per delivery: the App Group store and the channel.
    private var contentHandler: ((UNNotificationContent) -> Void)?
    private var bestAttempt: UNMutableNotificationContent?
    private var delivered = false

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        self.contentHandler = contentHandler
        guard let mutable = request.content.mutableCopy() as? UNMutableNotificationContent else {
            // No mutable content: the system copy is authoritative.
            deliver(request.content)
            return
        }
        bestAttempt = mutable
        guard let payload = WhalereinPushPayload.parse(userInfo: mutable.userInfo) else {
            // A foreign or malformed payload must not be rewritten.
            deliver(request.content)
            return
        }
        let store = Self.makeMetadataStore()
        let metadata = (try? store.entry(forRouteKey: payload.routeKey)) ?? nil
        let hidesTitle = store.hidesTitleOnLockScreen
        mutable.title = NotificationPushEnrichment.enrichedTitle(
            metadata: metadata,
            hidesTitleOnLockScreen: hidesTitle
        ) ?? Self.localized("PUSH_FALLBACK_TITLE")
        mutable.body = Self.localized(payload.bodyLocalizationKey)
        // Add the local routing identity the app needs for a tap; the payload
        // itself never carries a Host or session id.
        if let metadata {
            var userInfo = mutable.userInfo
            userInfo[Self.hostIdKey] = metadata.hostId
            userInfo[Self.sessionIdKey] = metadata.sessionId
            userInfo[Self.routeKeyKey] = payload.routeKey
            mutable.userInfo = userInfo
        }
        deliver(mutable)
    }

    /// The system calls this just before the extension is terminated. Deliver
    /// whatever was enriched so far (or the untouched content) exactly once.
    override func serviceExtensionTimeWillExpire() {
        if let bestAttempt {
            deliver(bestAttempt)
        }
    }

    // MARK: - Delivery

    private func deliver(_ content: UNNotificationContent) {
        guard !delivered, let handler = contentHandler else { return }
        delivered = true
        contentHandler = nil
        handler(content)
    }

    // MARK: - Dependencies

    /// The channel-scoped App Group store. A missing container degrades to an
    /// empty store: the extension then uses its generic copy instead of failing
    /// the delivery.
    private static func makeMetadataStore() -> NotificationMetadataStore {
        let channel = Bundle.main.infoDictionary?[channelKey] as? String
        let container = WhaleReinAppGroup.containerURL(forChannel: channel)
        return NotificationMetadataStore(
            containerURL: container,
            // The bucket is irrelevant for a cross-instance route-key lookup.
            instanceId: "notification-service"
        )
    }

    /// Resolve one of the extension's own localized strings.
    private static func localized(_ key: String) -> String {
        Bundle.main.localizedString(forKey: key, value: nil, table: nil)
    }

    // MARK: - Contract keys

    static let channelKey = "WhaleReinBuildChannel"
    static let routeKeyKey = "route_key"
    static let hostIdKey = "host_id"
    static let sessionIdKey = "session_id"
}
