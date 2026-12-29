// Runtime glue for local notifications and Live Activities.
//
// This file owns no policy. It reads Core's authoritative projections
// (`ConversationSnapshot.activity`, `ShellSnapshot.sessionAlerts`), forwards
// them to the two platform coordinators, acknowledges the alerts Core handed
// over, and routes notification taps through the existing `handleDeepLink`
// path. Identity transitions end every activity, cancel delivered
// notifications and clear the App Group metadata index.

import Foundation
import UIKit
import UserNotifications
import WhaleReinMobile

/// Small callback box that lets the settings model react to the runtime without
/// the model knowing about `AppRuntime` (and without the view referencing a
/// service-like protocol).
@MainActor
final class NotificationSettingsBridge {
    var onChange: () -> Void = {}
    var openSystemSettings: () -> Void = {
        guard let url = URL(string: UIApplication.openSettingsURLString) else { return }
        UIApplication.shared.open(url)
    }
}

/// Injected native dependencies resolved once per process. The App Group
/// identifier is channel-scoped so a debug/preview switch never reuses the
/// other channel's metadata index.
struct NotificationDependencies {
    let center: any NotificationCenterProviding
    let liveActivityProvider: any LiveActivityProviding
    let preferences: NotificationPreferencesStore
}

@MainActor
extension AppRuntime {
    // MARK: - Assembly

    /// App Group that stores the local display metadata for this build channel.
    static var notificationAppGroupIdentifier: String {
        switch BuildInfo.current.channel {
        case .preview:
            return "group.com.whalerein.ios.preview"
        case .dev, .prod:
            return NotificationMetadataStore.appGroupIdentifier
        }
    }

    static func makeNotificationDependencies(
        appGroupIdentifier: String
    ) -> NotificationDependencies {
        NotificationDependencies(
            center: SystemNotificationCenter(),
            liveActivityProvider: LiveActivityProviderFactory.makeDefault(),
            preferences: NotificationPreferencesStore(
                defaults: NotificationPreferencesStore.appGroupDefaults(
                    appGroupIdentifier: appGroupIdentifier
                )
            )
        )
    }

    /// The channel-scoped App Group metadata store. An injected store (unit
    /// tests) wins; otherwise the runtime resolves the channel's group
    /// container, and a missing container degrades to a no-op store.
    static func makeNotificationMetadataStore(
        environment: AppEnvironment,
        instanceId: String?
    ) -> NotificationMetadataStore {
        if let injected = environment.notificationMetadataStore { return injected }
        let container = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: environment.appGroupIdentifier
        )
        return NotificationMetadataStore(
            containerURL: container,
            instanceId: instanceId ?? environment.activeInstance?.id ?? "unpaired"
        )
    }

    static func makeNotificationSettingsModel(
        preferences: NotificationPreferencesStore,
        localNotifications: LocalNotificationCoordinator,
        liveActivity: SessionLiveActivityCoordinator,
        settingsBridge: NotificationSettingsBridge
    ) -> NotificationSettingsModel {
        NotificationSettingsModel(dependencies: NotificationSettingsModel.Dependencies(
            preferences: preferences,
            authorizationStatus: { await localNotifications.authorizationStatus },
            requestAuthorization: { await localNotifications.requestAuthorizationIfNeeded() },
            liveActivitiesSystemEnabled: { await liveActivity.systemActivitiesEnabled },
            liveActivitiesSupported: { await liveActivity.systemSupported },
            openSystemSettings: { settingsBridge.openSystemSettings() },
            onChange: { settingsBridge.onChange() }
        ))
    }

    /// Installs the app delegate's notification seams. The runtime keeps ownership
    /// of routing policy; the delegate only forwards.
    func installNotificationDelegate(_ delegate: AppDelegate) {
        notificationRouting = makeNotificationRouting()
        delegate.install(
            notificationCenter: notificationCenter,
            routing: notificationRouting,
            log: appLog
        )
        notificationDelegate = delegate
        delegate.installRemotePush(
            RemotePushRouting(
                didRegister: { [weak self] hex in
                    self?.handleRemoteDeviceToken(hex)
                },
                didFail: { [weak self] in
                    self?.handleRemoteDeviceTokenFailure()
                }
            )
        )
    }

    func makeNotificationRouting() -> NotificationRouting {
        NotificationRouting(
            shouldPresent: { [weak self] route in
                self?.notificationPresentationOptions(for: route) ?? []
            },
            open: { [weak self] route in
                self?.handleNotificationOpen(route)
            }
        )
    }

    /// Identity-scoped notification collaborators built identically on cold
    /// launch and after an instance switch.
    struct NotificationIdentityComponents {
        let metadataStore: NotificationMetadataStore
        let localNotifications: LocalNotificationCoordinator
        let liveActivity: SessionLiveActivityCoordinator
        let notifications: NotificationSettingsModel
    }

    static func makeNotificationIdentityComponents(
        environment: AppEnvironment,
        instanceId: String?,
        center: any NotificationCenterProviding,
        preferences: NotificationPreferencesStore,
        liveActivityProvider: any LiveActivityProviding,
        settingsBridge: NotificationSettingsBridge,
        appLog: AppLog
    ) -> NotificationIdentityComponents {
        let metadataStore = makeNotificationMetadataStore(
            environment: environment,
            instanceId: instanceId
        )
        metadataStore.hidesTitleOnLockScreen = preferences.hidesTitleOnLockScreen
        let localNotifications = LocalNotificationCoordinator(
            dependencies: LocalNotificationCoordinator.Dependencies(
                center: center,
                preferences: preferences,
                metadataStore: metadataStore,
                log: appLog
            )
        )
        let liveActivity = SessionLiveActivityCoordinator(
            provider: liveActivityProvider,
            preferences: preferences,
            metadataStore: metadataStore,
            log: appLog,
            clock: { Date() }
        )
        let notifications = makeNotificationSettingsModel(
            preferences: preferences,
            localNotifications: localNotifications,
            liveActivity: liveActivity,
            settingsBridge: settingsBridge
        )
        return NotificationIdentityComponents(
            metadataStore: metadataStore,
            localNotifications: localNotifications,
            liveActivity: liveActivity,
            notifications: notifications
        )
    }

    /// Wires Live Activity push-token callbacks guarded by the current
    /// activation generation and starts push-to-start observation. Shared by
    /// cold launch and identity reconfiguration so both paths behave identically.
    func startNotificationIdentityObservation() {
        let generation = activationGeneration
        liveActivity.configurePushTokenCallbacks(
            onPushToken: { [weak self] token in
                guard let self, self.activationGeneration == generation else { return }
                self.handleLiveActivityPushToken(token)
            },
            onPushToStartToken: { [weak self] hex in
                guard let self, self.activationGeneration == generation else { return }
                self.handlePushToStartToken(hex)
            }
        )
        liveActivity.startPushTokenObservation()
    }

    /// Rebuilds the identity-scoped pieces after an instance switch. Preferences,
    /// the center seam and the Live Activity provider stay device-scoped.
    func reconfigureNotificationIdentity() {
        let components = Self.makeNotificationIdentityComponents(
            environment: environment,
            instanceId: activeInstance?.id,
            center: notificationCenter,
            preferences: notificationPreferences,
            liveActivityProvider: liveActivityProvider,
            settingsBridge: notificationSettingsBridge,
            appLog: appLog
        )
        notificationMetadataStore = components.metadataStore
        localNotifications = components.localNotifications
        liveActivity = components.liveActivity
        notifications = components.notifications
        startNotificationIdentityObservation()
        notificationOpenRouteKey = nil
        notificationOpenSession = nil
        lastSyncedNotificationMetadataRevision = (nil, nil)
    }

    // MARK: - Projection driven bridging

    /// Coalesced request to reconcile notifications with the newest snapshot.
    /// Multiple projection callbacks collapse into one reconciliation pass.
    func notificationsDidChange() {
        notificationsPending = true
        guard notificationsTask == nil else { return }
        let generation = activationGeneration
        notificationsTask = Task { @MainActor [weak self] in
            while let self, !Task.isCancelled, self.activationGeneration == generation, self.notificationsPending {
                self.notificationsPending = false
                await self.processNotificationSnapshot(generation: generation)
            }
            if let self, !Task.isCancelled, self.activationGeneration == generation {
                self.notificationsTask = nil
            }
        }
    }

    private func processNotificationSnapshot(generation: UInt64) async {
        guard !Task.isCancelled,
              activationGeneration == generation,
              let bridge,
              !isRevoked,
              !isAccessBlocked else {
            return
        }
        let openConversationActivity = bridge.conversation?.activity
        if let openConversationActivity {
            notificationOpenRouteKey = openConversationActivity.routeKey
        }
        let activity = bridge.shell?.activeActivity ?? openConversationActivity
        let metadataRevision = (bridge.sessionList?.revision, bridge.shell?.revision)
        if metadataRevision != lastSyncedNotificationMetadataRevision {
            lastSyncedNotificationMetadataRevision = metadataRevision
            syncSessionMetadata(rows: bridge.sessionRows, hosts: bridge.hosts)
        }
        let alerts = bridge.shell?.sessionAlerts ?? []
        let openRouteKey = notificationOpenRouteKey
        let appIsActive = scene.phase == .active
        let systemAuthorized = await isNotificationsAuthorized()
        let liveActivitiesAllowed = await liveActivity.systemActivitiesEnabled
        guard !Task.isCancelled, activationGeneration == generation else { return }
        notificationsAuthorized = systemAuthorized
        let canUseRemoteAlerts = notificationPreferences.alertsEnabled && systemAuthorized
        let canUseRemoteLiveActivities =
            notificationPreferences.liveActivitiesEnabled && liveActivitiesAllowed
        if !canUseRemoteAlerts && !canUseRemoteLiveActivities {
            await clearPushRegistrationForSystemDenialIfNeeded()
            guard !Task.isCancelled, activationGeneration == generation else { return }
        }
        // Single delivery: once Cloud push is registered and the system
        // permission is granted, the remote copy is authoritative and the
        // local fallback for the same alert must not also fire.
        let pushRegistered = bridge.shell?.push.registrationReady ?? false
        let remoteDeliveryReady = systemAuthorized && pushRegistered
        // Live Activity remote APNs updates rely on the system Live Activities
        // switch rather than notification alert authorization.
        let remotePushEligible = liveActivitiesAllowed
            && pushRegistered
            && activeInstance?.service == .cloud

        await liveActivity.apply(
            projection: activity,
            hidesTitleOnLockScreen: notificationPreferences.hidesTitleOnLockScreen,
            remotePushEligible: remotePushEligible
        )
        guard !Task.isCancelled, activationGeneration == generation else { return }
        await localNotifications.consume(
            alerts: alerts,
            openRouteKey: openRouteKey,
            appIsActive: appIsActive,
            remoteDeliveryReady: remoteDeliveryReady
        )
        guard !Task.isCancelled, activationGeneration == generation, !alerts.isEmpty else {
            return
        }
        // Core is the dedupe authority: acknowledging what the coordinator
        // consumed removes the events from the shell projection so a replayed
        // snapshot cannot post them again.
        for alert in alerts {
            guard !Task.isCancelled, activationGeneration == generation else { return }
            await bridge.dispatchBestEffort(.ackSessionAlert(eventId: alert.eventId))
        }
    }

    // MARK: - Scene hooks

    func notificationsSceneDidLeaveForeground() async {
        await liveActivity.sceneDidLeaveForeground()
    }

    func notificationsSceneDidBecomeActive() async {
        await liveActivity.sceneDidBecomeActive()
        await liveActivity.reconcileSystemState()
        await notifications.refresh()
        // Re-read the OS authorization and (re)register with APNs when granted;
        // APNs delivers the token callback again, which republishes the Core
        // registration after a sign-in or account switch.
        await requestRemoteNotificationRegistrationIfAuthorized()
        notificationsDidChange()
    }

    /// Called once the cold-start restore settled, so a system-dismissed activity
    /// is reconciled before the first new projection arrives.
    func notificationsDidFinishLaunchRestore() async {
        await liveActivity.reconcileSystemState()
        await notifications.refresh()
        await requestRemoteNotificationRegistrationIfAuthorized()
        notificationsDidChange()
    }

    // MARK: - Preference reactions

    func notificationPreferencesDidChange() {
        notificationMetadataStore.hidesTitleOnLockScreen =
            notificationPreferences.hidesTitleOnLockScreen
        Task { @MainActor [weak self] in
            guard let self else { return }
            if !self.notificationPreferences.liveActivitiesEnabled {
                await self.liveActivity.disable()
            }
            if !self.notificationPreferences.alertsEnabled {
                await self.localNotifications.acknowledgeAll()
            }
            if !self.notificationPreferences.alertsEnabled
                && !self.notificationPreferences.liveActivitiesEnabled {
                await self.clearPushRegistrationForMasterSwitch()
            } else {
                await self.requestRemoteNotificationRegistrationIfAuthorized()
            }
            await self.notifications.refresh()
            self.notificationsDidChange()
        }
    }

    // MARK: - Identity lifecycle

    /// Ends activities, cancels delivered notifications and clears the App Group
    /// metadata index for the identity that is going away. The concrete
    /// coordinators are captured up front so a concurrent reconfigure cannot
    /// retarget this cleanup at the next identity.
    func cleanupIdentityScopedNotifications() {
        notificationsTask?.cancel()
        notificationsTask = nil
        notificationsPending = false
        let liveActivity = liveActivity
        let localNotifications = localNotifications
        let metadataStore = notificationMetadataStore
        notificationOpenRouteKey = nil
        notificationOpenSession = nil
        notificationDenialCleared = false
        lastSyncedNotificationMetadataRevision = (nil, nil)
        if let bridge {
            Task { @MainActor in
                // Best-effort: Core already sends its own DELETE on sign-out and
                // device revocation; this covers an instance switch that never
                // reached a Cloud sign-out.
                await bridge.dispatchBestEffort(.clearPushRegistration)
            }
        }
        Task { @MainActor in
            await liveActivity.clearForIdentityReset(notifyUnbound: false)
            await localNotifications.acknowledgeAll()
            try? metadataStore.removeAll()
        }
    }

    // MARK: - Session open / close

    /// A session opening is the user acknowledging that session: clear its
    /// delivered notifications and the badge, and remember its route key so a
    /// foreground `willPresent` for the same session is suppressed.
    func noteConversationOpened(hostId: String, sessionId: String) {
        notificationOpenSession = (hostId, sessionId)
        let routeKey = routeKey(hostId: hostId, sessionId: sessionId)
        notificationOpenRouteKey = routeKey
        guard let routeKey else { return }
        let remoteDeliveryReady = notificationsAuthorized && (bridge?.shell?.push.registrationReady ?? false)
        Task { @MainActor [weak self] in
            await self?.localNotifications.removeDelivered(
                routeKey: routeKey,
                remoteDeliveryReady: remoteDeliveryReady
            )
        }
    }

    func noteConversationClosed() {
        notificationOpenRouteKey = nil
        notificationOpenSession = nil
    }

    func routeKey(hostId: String, sessionId: String) -> String? {
        if let activity = bridge?.conversation?.activity,
           activity.session.hostId == hostId,
           activity.session.sessionId == sessionId {
            return activity.routeKey
        }
        if let row = bridge?.sessionRows.first(where: {
            $0.hostId == hostId && $0.sessionId == sessionId && !$0.routeKey.isEmpty
        }) {
            return row.routeKey
        }
        if let alert = bridge?.shell?.sessionAlerts.first(where: {
            $0.session.hostId == hostId && $0.session.sessionId == sessionId
        }) {
            return alert.routeKey
        }
        if let host = bridge?.hosts.first(where: { $0.hostId == hostId }) {
            return sessionRouteKey(
                hostId: hostId,
                hostFingerprint: host.fingerprint,
                sessionId: sessionId
            )
        }
        let entries = (try? notificationMetadataStore.load()) ?? [:]
        return entries
            .filter { $0.value.hostId == hostId && $0.value.sessionId == sessionId }
            .max { lhs, rhs in
                if lhs.value.updatedAt != rhs.value.updatedAt {
                    return lhs.value.updatedAt < rhs.value.updatedAt
                }
                return lhs.key < rhs.key
            }?
            .key
    }

    /// Keeps the App Group metadata index warm with every known session row so
    /// the Notification Service Extension can resolve local titles and routing
    /// identities even for sessions that have not opened a Live Activity yet.
    func syncSessionMetadata(rows: [SessionRow], hosts: [HostRow]) {
        let activeHostIds: Set<String>? = hosts.isEmpty
            ? nil
            : Set(hosts.map(\.hostId))
        guard !rows.isEmpty || activeHostIds != nil else { return }
        var batch: [String: NotificationMetadataEntry] = [:]
        var evictingRouteKeys: Set<String> = []
        batch.reserveCapacity(rows.count)
        for row in rows {
            let fallbackKey = sessionRouteKey(
                hostId: row.hostId,
                hostFingerprint: "",
                sessionId: row.sessionId
            )
            let routeKey = row.routeKey.isEmpty ? fallbackKey : row.routeKey
            if routeKey != fallbackKey {
                evictingRouteKeys.insert(fallbackKey)
            }
            let trimmedHostLabel = row.hostLabel.trimmingCharacters(in: .whitespacesAndNewlines)
            let hostLabel = trimmedHostLabel.isEmpty ? row.hostId : row.hostLabel
            let trimmedTitle = row.title.trimmingCharacters(in: .whitespacesAndNewlines)
            let title = trimmedTitle.isEmpty ? row.sessionId : row.title
            let updatedAt = row.updatedAtUnixMs > 0
                ? TimeInterval(row.updatedAtUnixMs) / 1000.0
                : 0
            batch[routeKey] = NotificationMetadataEntry(
                hostId: row.hostId,
                sessionId: row.sessionId,
                title: title,
                workspaceLabel: row.workspaceName,
                hostLabel: hostLabel,
                agentLabel: row.agentName,
                updatedAt: updatedAt
            )
        }
        try? notificationMetadataStore.syncBatch(
            batch,
            evictingRouteKeys: evictingRouteKeys,
            activeHostIds: activeHostIds
        )
    }

    // MARK: - Presentation / routing

    private func notificationPresentationOptions(
        for route: NotificationRoute
    ) -> UNNotificationPresentationOptions {
        guard notificationPreferences.alertsEnabled else { return [] }
        // The user is already looking at that session: no banner.
        if scene.phase == .active {
            if let openRouteKey = notificationOpenRouteKey, route.routeKey == openRouteKey {
                return []
            }
            if let openSession = notificationOpenSession,
               openSession.hostId == route.hostId,
               openSession.sessionId == route.sessionId {
                return []
            }
        }
        return [.banner, .sound]
    }

    /// A notification tap carries the same identity contract as a deep link, so
    /// it reuses the existing `pendingDeepLink` machinery (including cold-start
    /// buffering). Unknown or mismatched routes close any open conversation to
    /// show the session list instead of opening a foreign session (a cold-start
    /// route-key-only tap then continues with the normal landing).
    func handleNotificationOpen(_ route: NotificationRoute) {
        guard !isRevoked else { return }
        // A remote alert whose metadata was missing on this device carries only
        // a route key, so it cannot name a session. Fall back to the session
        // list rather than leaving an unrelated conversation open.
        guard let routeHostId = route.hostId, let routeSessionId = route.sessionId else {
            logNotificationOpen(route, outcome: "route_key_only")
            closeConversation()
            return
        }
        let codec = DeepLinkRoute(
            target: .session(hostId: routeHostId, sessionId: routeSessionId)
        )
        guard let parsed = DeepLinkRoute(url: codec.url),
              case let .session(hostId, sessionId, _) = parsed.target
        else {
            logNotificationOpen(route, outcome: "invalid_route")
            return
        }
        if let bridge, !bridge.hosts.isEmpty,
           !bridge.hosts.contains(where: { $0.hostId == hostId }) {
            logNotificationOpen(route, outcome: "mismatched_instance")
            closeConversation()
            return
        }
        let focus: SessionFocus? = switch route.phase {
        case SessionActivityPhaseValue.awaitingApproval.rawValue:
            .approval()
        case SessionActivityPhaseValue.awaitingQuestion.rawValue:
            .question()
        default:
            nil
        }
        handleDeepLink(.openSession(hostId: hostId, sessionId: sessionId, focus: focus))
    }

    // MARK: - Remote APNs registration

    private func isNotificationsAuthorized() async -> Bool {
        let status = await localNotifications.authorizationStatus
        return status == .authorized || status == .provisional || status == .ephemeral
    }

    /// Register with APNs when the system permission is already granted.
    ///
    /// Called after an explicit in-app authorization and on every activation,
    /// so a token obtained before sign-in is republished once a Cloud App
    /// session exists. A denied/disabled permission instead clears any stale
    /// Cloud registration (reverse sync).
    func requestRemoteNotificationRegistrationIfAuthorized() async {
        let authorized = await isNotificationsAuthorized()
        let liveActivitiesAllowed = await liveActivity.systemActivitiesEnabled
        notificationsAuthorized = authorized
        let canUseRemoteAlerts = notificationPreferences.alertsEnabled && authorized
        let canUseRemoteLiveActivities =
            notificationPreferences.liveActivitiesEnabled && liveActivitiesAllowed
        guard canUseRemoteAlerts || canUseRemoteLiveActivities else {
            await clearPushRegistrationForSystemDenialIfNeeded()
            return
        }
        notificationDenialCleared = false
        notificationDelegate?.requestRemoteNotificationRegistration()
        if remoteDeviceToken != nil {
            await publishPushRegistration()
        }
    }

    /// Forward one APNs device token to Core.
    func handleRemoteDeviceToken(_ tokenHex: String) {
        let normalized = tokenHex.lowercased()
        guard !normalized.isEmpty else { return }
        remoteDeviceToken = normalized
        appLog.log(
            .notice,
            .runtime,
            "push.token.forwarded",
            fields: [
                "outcome": "forwarded",
                "bytes": String(normalized.count / 2),
            ]
        )
        Task { @MainActor [weak self] in
            await self?.publishPushRegistration()
        }
    }

    func handleRemoteDeviceTokenFailure() {
        // The OS already logs the reason; only the outcome is safe to record.
        appLog.log(.notice, .runtime, "push.token.failed", fields: ["outcome": "failed"])
    }

    /// Forward one iOS 18 push-to-start token to Core.
    func handlePushToStartToken(_ tokenHex: String) {
        let normalized = tokenHex.lowercased()
        guard !normalized.isEmpty else { return }
        remotePushToStartToken = normalized
        appLog.log(
            .notice,
            .runtime,
            "push.pushToStart.forwarded",
            fields: [
                "outcome": "forwarded",
                // Bearer secret: only the byte length is recorded.
                "bytes": String(normalized.count / 2),
            ]
        )
        Task { @MainActor [weak self] in
            await self?.publishPushRegistration()
        }
    }

    /// Bind or unbind the focused Live Activity for remote updates.
    func handleLiveActivityPushToken(_ token: LiveActivityPushToken) {
        guard let bridge else { return }
        let generation = activationGeneration
        let action = RemotePushRegistration.liveActivityAction(
            hostId: token.hostId,
            sessionId: token.sessionId,
            routeKey: token.routeKey,
            activityTokenHex: token.tokenHex.isEmpty ? nil : token.tokenHex,
            startedAtUnixMs: token.startedAtUnixMs
        )
        Task { @MainActor [weak self] in
            guard let self, self.activationGeneration == generation else { return }
            await bridge.dispatchBestEffort(action)
            self.appLog.log(
                .info,
                .runtime,
                "liveActivity.pushToken",
                correlation: String(token.routeKey.prefix(8)),
                fields: [
                    "outcome": token.tokenHex.isEmpty ? "unbound" : "forwarded",
                ]
            )
        }
    }

    /// Publish the current desired registration to Core.
    private func publishPushRegistration() async {
        guard let bridge, let token = remoteDeviceToken else { return }
        let liveActivitiesAllowed = await liveActivity.systemActivitiesEnabled
        let effectiveAlerts = notificationPreferences.alertsEnabled && notificationsAuthorized
        let effectiveLiveActivities =
            notificationPreferences.liveActivitiesEnabled && liveActivitiesAllowed
        guard effectiveAlerts || effectiveLiveActivities else {
            await clearPushRegistrationForMasterSwitch()
            return
        }
        let preferences = PushPreferences(
            alertsEnabled: effectiveAlerts,
            approvalsEnabled: notificationPreferences.approvalsEnabled,
            completionEnabled: notificationPreferences.completionEnabled,
            liveActivitiesEnabled: effectiveLiveActivities
        )
        let action = RemotePushRegistration.action(
            deviceTokenHex: token,
            pushToStartTokenHex: remotePushToStartToken,
            channel: BuildInfo.current.channel,
            bundleIdentifier: Bundle.main.bundleIdentifier ?? "com.whalerein.ios",
            preferences: preferences
        )
        await bridge.dispatchBestEffort(action)
        appLog.log(
            .notice,
            .runtime,
            "push.registration.published",
            fields: [
                "outcome": "published",
                "environment": BuildInfo.current.apnsEnvironment,
                "bytes": String(token.count / 2),
            ]
        )
    }

    /// Master switch off: drop the Cloud registration. Idempotent.
    private func clearPushRegistrationForMasterSwitch() async {
        guard bridge?.shell?.push.registration != nil else { return }
        await bridge?.dispatchBestEffort(.clearPushRegistration)
        appLog.log(.notice, .runtime, "push.registration.cleared", fields: ["outcome": "master_off"])
    }

    /// Reverse sync: a denied or system-disabled permission clears a stale Cloud
    /// registration exactly once per denial period.
    private func clearPushRegistrationForSystemDenialIfNeeded() async {
        guard !notificationDenialCleared else { return }
        notificationDenialCleared = true
        guard bridge?.shell?.push.registration != nil else { return }
        await bridge?.dispatchBestEffort(.clearPushRegistration)
        appLog.log(.notice, .runtime, "push.registration.cleared", fields: ["outcome": "system_denied"])
    }

    private func logNotificationOpen(_ route: NotificationRoute, outcome: String) {
        appLog.log(
            .notice,
            .runtime,
            "notification.open",
            correlation: String(route.routeKey.prefix(8)),
            fields: ["outcome": outcome]
        )
    }
}
