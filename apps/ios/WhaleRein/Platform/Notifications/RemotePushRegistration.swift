// Remote push registration adapters.
//
// Pure mappings from the shell's local facts (build channel, notification
// preferences, APNs device token) to the Core registration action. Tokens are
// bearer secrets: only their presence and a truncated fingerprint ever reach a
// projection, and the token itself is forwarded straight to Core.

import Foundation
import WhaleReinMobile

enum RemotePushRegistration {
    static let platform = PushPlatform.ios

    /// Lowercase hexadecimal APNs token encoding, the wire contract.
    static func tokenHex(_ data: Data) -> String {
        data.map { String(format: "%02x", $0) }.joined()
    }

    /// Non-reversible log correlation value; never the token itself.
    static func tokenPrefix(_ hex: String) -> String {
        String(hex.prefix(8))
    }

    /// APNs environment for one build channel: dev → sandbox, preview/prod →
    /// production. Never derived from `#if DEBUG`.
    static func environment(for channel: BuildInfo.Channel) -> PushEnvironment {
        switch channel {
        case .dev: return .sandbox
        case .preview, .prod: return .production
        }
    }

    /// The per-event switches carried with the registration.
    @MainActor
    static func preferences(_ store: NotificationPreferencesStore) -> PushPreferences {
        PushPreferences(
            alertsEnabled: store.alertsEnabled,
            approvalsEnabled: store.approvalsEnabled,
            completionEnabled: store.completionEnabled,
            liveActivitiesEnabled: store.liveActivitiesEnabled
        )
    }

    /// Compose the Core registration action for one device token.
    static func action(
        deviceTokenHex: String,
        pushToStartTokenHex: String?,
        channel: BuildInfo.Channel,
        bundleIdentifier: String,
        preferences: PushPreferences
    ) -> AppAction {
        AppAction.setPushRegistration(
            platform: platform,
            bundleId: bundleIdentifier,
            environment: environment(for: channel),
            deviceToken: deviceTokenHex,
            pushToStartToken: pushToStartTokenHex,
            preferences: preferences
        )
    }

    /// Compose a Live Activity bind (`activityTokenHex` non-nil) or unbind.
    static func liveActivityAction(
        hostId: String,
        sessionId: String,
        routeKey: String,
        activityTokenHex: String?,
        startedAtUnixMs: Int64
    ) -> AppAction {
        AppAction.setLiveActivityRegistration(
            session: SessionRef(hostId: hostId, sessionId: sessionId),
            routeKey: routeKey,
            activityToken: activityTokenHex,
            startedAtUnixMs: startedAtUnixMs
        )
    }
}
