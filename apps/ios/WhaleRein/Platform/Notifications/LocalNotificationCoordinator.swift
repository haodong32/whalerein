// Delivery of Core's discrete session alerts as local notifications.
//
// Core owns the decision of when an alert exists (`ShellSnapshot.sessionAlerts`)
// and the dedupe identity (`event_id`). This coordinator only transports those
// events to the OS: it applies the user's switches and the foreground
// same-session suppression, posts a redacted generic body, mirrors the alert
// labels into the App Group metadata index for Phase 2, and keeps the badge in
// sync with the attention notifications the user has not viewed yet.
//
// Log fields are limited to allowlisted scalars (`outcome`, `count`); the only
// identifier ever attached is a truncated route-key prefix.

import Foundation
import UserNotifications
import WhaleReinMobile

@MainActor
final class LocalNotificationCoordinator {
    struct Dependencies {
        let center: any NotificationCenterProviding
        let preferences: NotificationPreferencesStore
        let metadataStore: NotificationMetadataStore
        let log: AppLog
        var clock: () -> Date = Date.init
        var now: () -> Int64 = { Int64(Date().timeIntervalSince1970 * 1000) }
    }

    /// Bounded replay guard. Core acks the events it hands over, so this set only
    /// covers a snapshot that is delivered twice before the ack settles.
    static let maximumTrackedEvents = 256

    private let dependencies: Dependencies
    private var seenEventIds: [String] = []
    private var seenEventIdSet: Set<String> = []
    /// Posted notification identifiers per route key, so opening a session can
    /// clear exactly that session's delivered notifications.
    private var postedIdentifiersByRoute: [String: [String]] = [:]
    private var attentionRouteKeys: Set<String> = []

    init(dependencies: Dependencies) {
        self.dependencies = dependencies
    }

    // MARK: - Delivery

    /// Consumes one authoritative snapshot of pending alerts.
    ///
    /// The runtime acknowledges the events after this call, so an alert that is
    /// filtered here (switch off, foreground same-session) is intentionally not
    /// delivered later.
    func consume(
        alerts: [SessionAlertEvent],
        openRouteKey: String?,
        appIsActive: Bool,
        remoteDeliveryReady: Bool = false
    ) async {
        guard dependencies.preferences.alertsEnabled else {
            remember(alerts.map(\.eventId))
            // Remote APNs copies are not in the local route map, so a switch
            // turned off on this device may still have delivered copies to
            // clear even when nothing was posted locally.
            let delivered = await dependencies.center.deliveredNotifications()
            if !postedIdentifiersByRoute.isEmpty
                || !attentionRouteKeys.isEmpty
                || !delivered.isEmpty {
                await clearDeliveredState()
                log("notifications.disabled", routeKey: nil, fields: ["outcome": "cleared"])
            }
            return
        }

        var posted = 0
        var suppressed = 0
        var deferred = 0
        for alert in alerts {
            guard !seenEventIdSet.contains(alert.eventId) else { continue }
            remember([alert.eventId])
            upsertMetadata(for: alert)
            guard isEnabled(phase: alert.phase) else {
                suppressed += 1
                continue
            }
            // Cloud push is authoritative once the registration is confirmed:
            // the same alert must not also be posted locally. The metadata
            // mirror above still runs so the NSE can enrich the remote copy.
            if remoteDeliveryReady {
                deferred += 1
                continue
            }
            // The user is looking at this session: drop silently and let the
            // runtime ack so Core never re-raises it.
            if appIsActive, alert.routeKey == openRouteKey {
                suppressed += 1
                continue
            }
            if await post(alert) {
                posted += 1
            }
        }
        if posted > 0 || suppressed > 0 || deferred > 0 {
            let outcome = posted > 0 ? "posted" : (deferred > 0 ? "remote_delivery" : "suppressed")
            log(
                posted > 0 ? "notifications.posted" : "notifications.suppressed",
                routeKey: nil,
                fields: [
                    "outcome": outcome,
                    "count": String(posted + suppressed + deferred),
                ]
            )
        }
        // Once Cloud push is confirmed it owns the badge, including remote
        // attention copies that never enter `attentionRouteKeys`. A local
        // fallback posted earlier must not overwrite the APNs-managed count on
        // a later consume (even an empty/alerts-deferred one).
        if !remoteDeliveryReady {
            await updateBadge()
        }
    }

    /// Identity reset / notifications switched off: drop everything we own and
    /// forget the replay guard so a new identity starts from a clean slate.
    func acknowledgeAll() async {
        seenEventIds.removeAll()
        seenEventIdSet.removeAll()
        await clearDeliveredState()
    }

    /// Called when a session opens: its delivered notifications and the badge
    /// belong to the visit that is starting, not to the previous one.
    func removeDelivered(routeKey: String, remoteDeliveryReady: Bool) async {
        var identifiers = postedIdentifiersByRoute.removeValue(forKey: routeKey) ?? []
        // Remote APNs copies never enter `postedIdentifiersByRoute`; match the
        // delivered inventory so a visit clears its own remote copy without
        // touching notifications for other sessions.
        let delivered = await dependencies.center.deliveredNotifications()
        let remoteIdentifiers = delivered
            .filter { $0.routeKey == routeKey }
            .map(\.identifier)
        for identifier in remoteIdentifiers where !identifiers.contains(identifier) {
            identifiers.append(identifier)
        }
        if !identifiers.isEmpty {
            dependencies.center.removePending(identifiers: identifiers)
            dependencies.center.removeDelivered(identifiers: identifiers)
        }
        attentionRouteKeys.remove(routeKey)
        // Remote notifications for other sessions never enter `attentionRouteKeys`;
        // keep their distinct attention route count reflected in the badge
        // instead of zeroing out or counting terminal completion alerts.
        let remainingRemoteAttentionRoutes = Set(
            delivered
                .filter { notification in
                    notification.routeKey != routeKey
                        && !postedIdentifiersByRoute.keys.contains(notification.routeKey)
                        && Self.countsTowardBadge(phaseWireValue: notification.phase)
                }
                .map(\.routeKey)
        )
        // While Cloud push is authoritative for alerts it also owns the badge;
        // opening a session still clears its delivered copy and local
        // attention state, but must not write the local count over APNs.
        if !remoteDeliveryReady {
            await dependencies.center.setBadge(
                attentionRouteKeys.union(remainingRemoteAttentionRoutes).count
            )
        }
        log("notifications.cleared", routeKey: routeKey, fields: ["outcome": "session_opened"])
    }

    func clearBadge() async {
        attentionRouteKeys.removeAll()
        await dependencies.center.setBadge(0)
    }

    // MARK: - Authorization

    func requestAuthorizationIfNeeded() async -> Bool {
        let status = await dependencies.center.authorizationStatus()
        if status != .notDetermined {
            // Already answered (or restricted): do not prompt again.
            dependencies.preferences.hasRequestedAuthorization = true
            return status == .authorized || status == .provisional || status == .ephemeral
        }
        dependencies.preferences.hasRequestedAuthorization = true
        do {
            let granted = try await dependencies.center.requestAuthorization(
                options: [.alert, .sound, .badge]
            )
            log("notifications.authorization", routeKey: nil, fields: [
                "outcome": granted ? "granted" : "denied"
            ])
            return granted
        } catch {
            log("notifications.authorization", routeKey: nil, fields: ["outcome": "failed"])
            return false
        }
    }

    var authorizationStatus: UNAuthorizationStatus {
        get async { await dependencies.center.authorizationStatus() }
    }

    // MARK: - Posting

    private func isEnabled(phase: SessionActivityPhase) -> Bool {
        switch phase {
        case .awaitingApproval, .awaitingQuestion:
            return dependencies.preferences.approvalsEnabled
        case .completed, .failed:
            return dependencies.preferences.completionEnabled
        case .running:
            // Core only raises alerts for the four reminder phases.
            return false
        }
    }

    private func post(_ alert: SessionAlertEvent) async -> Bool {
        let content = UNMutableNotificationContent()
        let hidesTitle = dependencies.preferences.hidesTitleOnLockScreen
        content.title = hidesTitle || alert.title.isEmpty
            ? L10n.notificationsGenericTitle.string
            : alert.title
        content.body = Self.body(for: alert.phase)
        content.sound = .default
        content.threadIdentifier = alert.routeKey
        content.userInfo = [
            NotificationRoute.routeKeyKey: alert.routeKey,
            NotificationRoute.hostIdKey: alert.session.hostId,
            NotificationRoute.sessionIdKey: alert.session.sessionId,
            NotificationRoute.phaseKey: Self.phaseWireValue(alert.phase),
        ]
        content.interruptionLevel = Self.needsAttention(alert.phase) ? .timeSensitive : .active

        let request = UNNotificationRequest(
            identifier: alert.eventId,
            content: content,
            trigger: nil
        )
        do {
            try await dependencies.center.add(request)
        } catch {
            log("notifications.posted", routeKey: alert.routeKey, fields: ["outcome": "failed"])
            return false
        }
        postedIdentifiersByRoute[alert.routeKey, default: []].append(alert.eventId)
        if Self.needsAttention(alert.phase) {
            attentionRouteKeys.insert(alert.routeKey)
        }
        return true
    }

    private func updateBadge() async {
        await dependencies.center.setBadge(attentionRouteKeys.count)
    }

    private func clearDeliveredState() async {
        let identifiers = postedIdentifiersByRoute.values.flatMap { $0 }
        if !identifiers.isEmpty {
            dependencies.center.removePending(identifiers: identifiers)
            dependencies.center.removeDelivered(identifiers: identifiers)
        }
        // Also clear remote-delivered copies (and anything untracked from an
        // earlier launch). All delivered notifications this app owns are
        // identity-scoped session alerts.
        dependencies.center.removeAllDelivered()
        postedIdentifiersByRoute.removeAll()
        attentionRouteKeys.removeAll()
        await dependencies.center.setBadge(0)
    }

    private func upsertMetadata(for alert: SessionAlertEvent) {
        // The metadata index holds labels only; it never carries message
        // content or credentials.
        try? dependencies.metadataStore.upsert(
            routeKey: alert.routeKey,
            hostId: alert.session.hostId,
            sessionId: alert.session.sessionId,
            title: alert.title,
            workspaceLabel: nil,
            hostLabel: alert.hostLabel,
            agentLabel: alert.agentLabel
        )
    }

    // MARK: - Replay guard

    private func remember(_ eventIds: [String]) {
        for eventId in eventIds where !eventId.isEmpty {
            guard seenEventIdSet.insert(eventId).inserted else { continue }
            seenEventIds.append(eventId)
        }
        if seenEventIds.count > Self.maximumTrackedEvents {
            let overflow = seenEventIds.count - Self.maximumTrackedEvents
            let dropped = seenEventIds.prefix(overflow)
            seenEventIds.removeFirst(overflow)
            seenEventIdSet.subtract(dropped)
        }
    }

    // MARK: - Logging

    /// Truncated, non-reversible route-key prefix used in logs.
    static func routeKeyPrefix(_ routeKey: String) -> String {
        String(routeKey.prefix(8))
    }

    private func log(
        _ event: String,
        routeKey: String?,
        fields: [String: String]
    ) {
        dependencies.log.log(
            .info,
            .runtime,
            event,
            correlation: routeKey.map(Self.routeKeyPrefix),
            fields: fields
        )
    }

    // MARK: - Copy

    static func needsAttention(_ phase: SessionActivityPhase) -> Bool {
        phase == .awaitingApproval || phase == .awaitingQuestion
    }

    static func countsTowardBadge(phaseWireValue: String?) -> Bool {
        guard let phaseWireValue else { return true }
        return phaseWireValue == SessionActivityPhaseValue.awaitingApproval.rawValue
            || phaseWireValue == SessionActivityPhaseValue.awaitingQuestion.rawValue
    }

    static func phaseWireValue(_ phase: SessionActivityPhase) -> String {
        switch phase {
        case .running:
            return SessionActivityPhaseValue.running.rawValue
        case .awaitingApproval:
            return SessionActivityPhaseValue.awaitingApproval.rawValue
        case .awaitingQuestion:
            return SessionActivityPhaseValue.awaitingQuestion.rawValue
        case .completed:
            return SessionActivityPhaseValue.completed.rawValue
        case .failed:
            return SessionActivityPhaseValue.failed.rawValue
        }
    }

    /// Generic per-phase body. It never contains session content.
    static func body(for phase: SessionActivityPhase) -> String {
        switch phase {
        case .awaitingApproval:
            return L10n.notificationsApprovalBody.string
        case .awaitingQuestion:
            return L10n.notificationsQuestionBody.string
        case .completed:
            return L10n.notificationsCompletedBody.string
        case .failed:
            return L10n.notificationsFailedBody.string
        case .running:
            return L10n.notificationsGenericTitle.string
        }
    }
}
