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
    /// Owns the exactly-once content-handler guarantee and the time-expiry
    /// fallback; the decision logic lives in `SharedLiveActivity`.
    private var gate = NotificationDeliveryGate<UNNotificationContent>()

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        gate.begin(handler: contentHandler)
        guard let mutable = request.content.mutableCopy() as? UNMutableNotificationContent else {
            // No mutable content: the system copy is authoritative.
            gate.deliver(request.content)
            return
        }
        gate.remember(mutable)
        guard let payload = WhalereinPushPayload.parse(userInfo: mutable.userInfo) else {
            // A foreign or malformed payload must not be rewritten.
            gate.deliver(request.content)
            return
        }
        let store = Self.makeMetadataStore()
        let metadata = (try? store.entry(forRouteKey: payload.routeKey)) ?? nil
        let plan = NotificationPushEnrichment.plan(
            payload: payload,
            metadata: metadata,
            hidesTitleOnLockScreen: store.hidesTitleOnLockScreen
        )
        let content = plan.resolvedContent(
            fallbackTitle: Self.localized("PUSH_FALLBACK_TITLE"),
            localize: Self.localized
        )
        mutable.title = content.title
        mutable.body = content.body
        mutable.threadIdentifier = content.threadIdentifier
        // Add the local routing identity the app needs for a tap; the payload
        // itself never carries a Host or session id.
        if !content.routingUserInfo.isEmpty {
            mutable.userInfo = content.applying(to: mutable.userInfo)
        }
        gate.deliver(mutable)
    }

    /// The system calls this just before the extension is terminated. Deliver
    /// whatever was enriched so far (or the untouched content) exactly once.
    override func serviceExtensionTimeWillExpire() {
        gate.deliverBestAttempt()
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
}
