// UIApplicationDelegate host for notification presentation and taps.
//
// The runtime owns all routing policy. This delegate only forwards: the
// `UNUserNotificationCenter` it installs itself on is the injected seam, the
// foreground decision comes from `NotificationRouting.shouldPresent`, and a tap
// is handed to `NotificationRouting.open`, which buffers a deep link through the
// runtime's existing `pendingDeepLink` path.
//
// Remote APNs registration is runtime-driven: `installRemotePush` injects the
// callbacks, `requestRemoteNotificationRegistration` asks the system, and the
// device-token callbacks forward a redacted hex token to Core. Only an outcome
// and a byte count are ever logged.

import Foundation
import UIKit
import UserNotifications

/// The identity carried by one delivered notification.
///
/// A local notification (and a remote copy the Notification Service Extension
/// could enrich from the App Group metadata) carries the route key plus the
/// Host/session ids. A valid remote copy whose metadata was absent on this
/// device carries only the route key: it may still present a banner, but it
/// cannot deep-link to a session.
struct NotificationRoute: Equatable, Sendable {
    /// Shared with the Notification Service Extension's writer seam.
    static let routeKeyKey = NotificationPushUserInfo.routeKey
    static let hostIdKey = NotificationPushUserInfo.hostId
    static let sessionIdKey = NotificationPushUserInfo.sessionId
    static let phaseKey = NotificationPushUserInfo.phase

    /// Route key of a delivered notification: the top-level key the app or the
    /// Notification Service Extension wrote, or the nested `whalerein` payload
    /// for a remote copy the extension could not enrich from metadata.
    static func routeKey(from userInfo: [AnyHashable: Any]) -> String? {
        if let routeKey = userInfo[routeKeyKey] as? String, !routeKey.isEmpty {
            return routeKey
        }
        return WhalereinPushPayload.parse(userInfo: userInfo)?.routeKey
    }

    let routeKey: String
    let hostId: String?
    let sessionId: String?
    /// Desensitized alert phase (`awaiting_approval`, `awaiting_question`, ...)
    /// when known, used to focus the matching action sheet on tap.
    let phase: String?

    init(
        routeKey: String,
        hostId: String?,
        sessionId: String?,
        phase: String? = nil
    ) {
        self.routeKey = routeKey
        self.hostId = hostId
        self.sessionId = sessionId
        self.phase = phase
    }

    /// Safe parse: a notification that does not carry a route key is not
    /// routable and is never logged with its contents.
    init?(userInfo: [AnyHashable: Any]) {
        guard let routeKey = Self.routeKey(from: userInfo) else { return nil }
        self.routeKey = routeKey
        self.hostId = Self.nonEmptyString(userInfo[Self.hostIdKey])
        self.sessionId = Self.nonEmptyString(userInfo[Self.sessionIdKey])
        self.phase = Self.nonEmptyString(userInfo[Self.phaseKey])
            ?? WhalereinPushPayload.parse(userInfo: userInfo)?.phase.rawValue
    }

    private static func nonEmptyString(_ value: Any?) -> String? {
        guard let value = value as? String, !value.isEmpty else { return nil }
        return value
    }
}

/// Runtime-installed routing closures. Main-actor isolated because the runtime
/// state they read (foreground scene, open session) lives on `AppRuntime`.
/// Runtime-installed remote-push closures.
///
/// The device token is a bearer secret: it is forwarded to Core, never logged.
@MainActor
struct RemotePushRouting {
    var didRegister: (String) -> Void
    var didFail: () -> Void
}

@MainActor
struct NotificationRouting {
    var shouldPresent: (NotificationRoute) -> UNNotificationPresentationOptions
    var open: (NotificationRoute) -> Void

    static let disabled = NotificationRouting(
        shouldPresent: { _ in [] },
        open: { _ in }
    )
}

@MainActor
final class AppDelegate: NSObject, UIApplicationDelegate {
    private var notificationCenter: (any NotificationCenterProviding)?
    private var routing: NotificationRouting?
    private var remotePush: RemotePushRouting?
    private var notificationLog: AppLog = .shared
    /// A cold-start tap can arrive before the runtime exists; the route is
    /// buffered here and replayed once the runtime installs its seams.
    private var pendingRoute: NotificationRoute?

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        _ = application
        _ = launchOptions
        // UIKit requires the notification delegate before launch returns or a
        // cold-start tap is dropped. The runtime replaces this seam with the
        // injected one as soon as it is assembled; both wrap the same system
        // center.
        let center = SystemNotificationCenter()
        notificationCenter = center
        center.setDelegate(self)
        return true
    }

    /// Single injection point for the runtime seams.
    func install(
        notificationCenter: any NotificationCenterProviding,
        routing: NotificationRouting,
        log: AppLog
    ) {
        self.notificationCenter = notificationCenter
        self.routing = routing
        self.notificationLog = log
        notificationCenter.setDelegate(self)
        if let route = pendingRoute {
            pendingRoute = nil
            routing.open(route)
        }
    }

    /// Inject the runtime's remote-push callbacks.
    func installRemotePush(_ routing: RemotePushRouting) {
        self.remotePush = routing
    }

    /// Ask APNs for a device token. The runtime calls this only when the system
    /// notification permission is already granted.
    func requestRemoteNotificationRegistration() {
        UIApplication.shared.registerForRemoteNotifications()
    }

    private func deliver(_ route: NotificationRoute?) {
        guard let route else { return }
        guard let routing else {
            pendingRoute = route
            return
        }
        routing.open(route)
    }

    // MARK: - Phase 2 remote-notification seams

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        _ = application
        let hex = RemotePushRegistration.tokenHex(deviceToken)
        // Redacted seam: only the byte count is recorded, never the token.
        notificationLog.log(
            .notice,
            .runtime,
            "push.token.registered",
            fields: ["outcome": "registered", "bytes": String(deviceToken.count)]
        )
        remotePush?.didRegister(hex)
    }

    func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        _ = application
        _ = error
        notificationLog.log(
            .notice,
            .runtime,
            "push.token.failed",
            fields: ["outcome": "failed"]
        )
        remotePush?.didFail()
    }
}

extension AppDelegate: UNUserNotificationCenterDelegate {
    /// Foreground presentation policy for one routed notification. Until the
    /// runtime installs its routing seam (launch window), fail closed instead
    /// of showing a banner/sound that may ignore persisted alert preferences or
    /// suppress the session already on screen.
    @MainActor
    static func foregroundPresentation(
        routing: NotificationRouting?,
        route: NotificationRoute?
    ) -> UNNotificationPresentationOptions {
        guard let route, let routing else { return [] }
        return routing.shouldPresent(route)
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        _ = center
        let route = NotificationRoute(userInfo: notification.request.content.userInfo)
        let decide: @MainActor () -> UNNotificationPresentationOptions = { [weak self] in
            guard let self else { return [] }
            return Self.foregroundPresentation(routing: self.routing, route: route)
        }
        // Delegate callbacks are delivered on the main thread; the guarded
        // fallback keeps a hypothetical off-main callback safe.
        if Thread.isMainThread {
            completionHandler(MainActor.assumeIsolated { decide() })
        } else {
            Task { @MainActor in completionHandler(decide()) }
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        _ = center
        let route = NotificationRoute(userInfo: response.notification.request.content.userInfo)
        Task { @MainActor [weak self] in
            self?.deliver(route)
        }
        completionHandler()
    }
}
