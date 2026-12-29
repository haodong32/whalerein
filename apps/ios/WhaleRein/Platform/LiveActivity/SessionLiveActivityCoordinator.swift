// Single-session Live Activity reconciler driven by Core's `ActivityProjection`.
//
// Reconciles desired Core state against `Activity<SessionActivityAttributes>.activities`
// as the OS source of truth: adopts surviving or push-to-start cards, enforces
// at most one active card, ends terminal turns with the dismissal window, and
// ends cleared/disabled/privacy-changed cards immediately. Log fields are
// limited to allowlisted scalars (truncated route-key prefix and token length).

import Foundation
import WhaleReinMobile

/// One arrived Live Activity APNs push token, with the identity that owns it.
struct LiveActivityPushToken: Equatable, Sendable {
    let hostId: String
    let sessionId: String
    let routeKey: String
    let tokenHex: String
    let startedAtUnixMs: Int64
}

@MainActor
final class SessionLiveActivityCoordinator {
    /// How long a completed or failed activity remains on the Lock Screen
    /// before iOS dismisses it automatically.
    static let terminalDismissalWindow: TimeInterval = 300
    /// ActivityKit ends a Live Activity after 8 hours; clamp older fixture or
    /// clock-skewed timestamps so the timer never overflows the island.
    static let maximumActivityLifetime: TimeInterval = 8 * 3600
    /// Stale deadline while the Cloud can refresh the card through APNs. The
    /// background entry may extend remote activity for at most this hour.
    static let remoteStaleWindow: TimeInterval = 3600
    /// Stale deadline for a local-only card: after five minutes the phase can
    /// no longer be trusted, so the UI asks the user to reopen the app.
    static let localStaleWindow: TimeInterval = 300

    /// Push update capability for a tracked Live Activity activation.
    ///
    /// Transitions are one-way within an activation:
    /// - `.localOnly`: started while remote push was not eligible; eligible for
    ///   a one-time foreground upgrade to a `.token` activity once Cloud push
    ///   registration is ready.
    /// - `.remoteRequested`: started with `pushType: .token`, but the provider
    ///   fell back to a tokenless local activity; stays local for the rest of
    ///   this activation instead of restart-looping on every projection.
    /// - `.remoteActive`: started with `pushType: .token` and accepted by the
    ///   OS, so APNs updates keep the card fresh under the remote stale window.
    private enum ActivityPushMode: Equatable {
        case localOnly
        case remoteRequested
        case remoteActive

        var usesRemoteStaleWindow: Bool {
            self == .remoteActive
        }

        var canUpgradeToRemote: Bool {
            self == .localOnly
        }

        var logValue: String {
            switch self {
            case .remoteActive: return "active"
            case .localOnly, .remoteRequested: return "local"
            }
        }
    }

    private struct Tracked {
        var activityId: String
        var hostId: String
        var sessionId: String
        var routeKey: String
        var startedAtUnixMs: Int64
        var activationKey: String
        var hidesTitle: Bool
        var contentState: SessionActivityContentState
        var pushMode: ActivityPushMode
    }

    /// One activation the user swiped away in the system UI. Kept per route so
    /// focusing another session cannot resurrect a dismissed card.
    private struct DismissedActivation: Equatable {
        let routeKey: String
        let activationKey: String
    }

    private let provider: any LiveActivityProviding
    private let preferences: NotificationPreferencesStore
    private let metadataStore: NotificationMetadataStore
    private let log: AppLog
    private let clock: () -> Date
    /// Called when the OS hands over an activity push token.
    private var onPushToken: ((LiveActivityPushToken) -> Void)?
    /// Called when the iOS 18 push-to-start token changes.
    private var onPushToStartToken: ((String) -> Void)?

    private var tracked: Tracked?
    /// Newest projection seen while the scene was backgrounded, replayed by
    /// `sceneDidBecomeActive()`.
    private var latest: (projection: ActivityProjection, hidesTitle: Bool, remotePushEligible: Bool)?
    private var isForeground = true
    /// Activations the user dismissed in the system UI; do not resurrect them.
    /// Bounded so a long-lived process keeps only the most recent dismissals.
    private var dismissedActivations: [DismissedActivation] = []
    private static let maximumDismissedActivations = 32
    /// This activation already ended with a terminal phase.
    private var endedActivationKey: String?
    /// Serializes the async entry points that mutate focus and activity state.
    /// Each of them suspends on ActivityKit calls; without this gate an
    /// overlapping foreground replay, identity reset, disable or system-state
    /// reconciliation can interleave and start a second activity, leave an
    /// identity's card behind, or clear a focus the newer entry just started.
    private var applyIsHeld = false
    private var applyWaiters: [CheckedContinuation<Void, Never>] = []

    init(
        provider: any LiveActivityProviding,
        preferences: NotificationPreferencesStore,
        metadataStore: NotificationMetadataStore,
        log: AppLog,
        clock: @escaping () -> Date,
        onPushToken: ((LiveActivityPushToken) -> Void)? = nil,
        onPushToStartToken: ((String) -> Void)? = nil
    ) {
        self.provider = provider
        self.preferences = preferences
        self.metadataStore = metadataStore
        self.log = log
        self.clock = clock
        self.onPushToken = onPushToken
        self.onPushToStartToken = onPushToStartToken
    }

    /// Replaces the push-token callbacks after construction so cold-launch
    /// assembly can wire them once `AppRuntime` is initialized.
    func configurePushTokenCallbacks(
        onPushToken: @escaping (LiveActivityPushToken) -> Void,
        onPushToStartToken: @escaping (String) -> Void
    ) {
        self.onPushToken = onPushToken
        self.onPushToStartToken = onPushToStartToken
    }

    /// Subscribe to the push-to-start token. Safe to call once per coordinator.
    func startPushTokenObservation() {
        provider.observePushToStartTokenUpdates { [weak self] data in
            let hex = data.map { String(format: "%02x", $0) }.joined()
            Task { @MainActor [weak self] in
                guard let self, !hex.isEmpty else { return }
                self.onPushToStartToken?(hex)
            }
        }
    }

    var currentSessionKey: String? {
        tracked?.routeKey
    }

    /// True when the platform supports Live Activities and the user has not
    /// disabled them system-wide.
    var systemActivitiesEnabled: Bool {
        get async {
            guard await provider.isSupported() else { return false }
            return await provider.areActivitiesEnabled()
        }
    }

    /// Whether this platform can render Live Activities at all. Settings uses it
    /// to distinguish "unsupported on this device" from "disabled in iOS
    /// Settings", which are different fixes for the user.
    var systemSupported: Bool {
        get async { await provider.isSupported() }
    }

    // MARK: - Projection

    /// - Parameter remotePushEligible: true when the app can receive remote APNs
    ///   pushes for this activity (Cloud instance, system permission granted and
    ///   the push registration ready). The coordinator then asks the provider
    ///   for a `.token` activity and uses the remote stale policy.
    func apply(
        projection: ActivityProjection?,
        hidesTitleOnLockScreen: Bool,
        remotePushEligible: Bool = false
    ) async {
        await acquireApply()
        defer { releaseApply() }
        await applyProjection(
            projection: projection,
            hidesTitleOnLockScreen: hidesTitleOnLockScreen,
            remotePushEligible: remotePushEligible
        )
    }

    private func applyProjection(
        projection: ActivityProjection?,
        hidesTitleOnLockScreen: Bool,
        remotePushEligible: Bool
    ) async {
        guard let projection else {
            latest = nil
            // When Core no longer projects an active session, clear any
            // tracked or orphaned non-terminal activity immediately so a
            // "Running" card can never linger on the Lock Screen.
            let privacyChanged = tracked.map {
                $0.hidesTitle != hidesTitleOnLockScreen
            } ?? false
            await endTracked(
                immediate: true,
                outcome: privacyChanged ? "privacy_changed" : "projection_cleared"
            )
            await endOtherSystemActivities(
                excluding: nil,
                onlyNonTerminal: true,
                hidesTitleOnLockScreen: hidesTitleOnLockScreen
            )
            return
        }
        latest = (projection, hidesTitleOnLockScreen, remotePushEligible)
        await applyLatest()
    }

    /// Background entry: no new request may be issued from here on.
    func sceneDidLeaveForeground() async {
        await acquireApply()
        defer { releaseApply() }
        isForeground = false
    }

    /// Foreground return: replay the newest projection, which issues a request
    /// that was deferred while backgrounded.
    func sceneDidBecomeActive() async {
        await acquireApply()
        defer { releaseApply() }
        isForeground = true
        await applyLatest()
    }

    /// Resume/settings reconciliation: a tracked activity that the system no
    /// longer lists was dismissed by the user, so focus is dropped instead of
    /// being revived. The push-token observation is cancelled and the Cloud
    /// binding is deleted, exactly like an explicit end.
    func reconcileSystemState() async {
        await acquireApply()
        defer { releaseApply() }
        guard let tracked else { return }
        let activeIds = await provider.activeActivityIds()
        guard !activeIds.contains(tracked.activityId) else { return }
        provider.cancelPushTokenObservation(activityId: tracked.activityId)
        rememberDismissed(routeKey: tracked.routeKey, activationKey: tracked.activationKey)
        self.tracked = nil
        notifyUnbound(tracked)
        logEvent(
            "liveActivity.reconciled",
            routeKey: tracked.routeKey,
            fields: ["outcome": "system_dismissed", "count": String(activeIds.count)]
        )
    }

    // MARK: - Lifecycle

    /// User disabled Live Activities: remove every activity now, including the
    /// previous focus.
    func disable() async {
        await acquireApply()
        defer { releaseApply() }
        await disableLocked()
    }

    /// `disable()` body; callers already hold the apply gate.
    private func disableLocked() async {
        let hadTracked = tracked != nil
        let previous = tracked
        if let previous {
            provider.cancelPushTokenObservation(activityId: previous.activityId)
        }
        await provider.endAll(immediate: true, staleDate: staleDate(previous))
        if let previous {
            notifyUnbound(previous)
        }
        tracked = nil
        endedActivationKey = nil
        dismissedActivations.removeAll()
        if hadTracked {
            logEvent("liveActivity.ended", routeKey: nil, fields: ["outcome": "disabled"])
        }
    }

    /// Identity reset / sign-out / instance switch: nothing the previous
    /// identity requested may survive. Pass `notifyUnbound: false` when the
    /// caller already cleared the device's Cloud push registration, so teardown
    /// cannot race a redundant unbind against a new identity's bridge.
    func clearForIdentityReset(notifyUnbound: Bool = true) async {
        await acquireApply()
        defer { releaseApply() }
        let previous = tracked
        if let previous {
            provider.cancelPushTokenObservation(activityId: previous.activityId)
        }
        await provider.endAll(immediate: true, staleDate: staleDate(previous))
        if notifyUnbound, let previous {
            self.notifyUnbound(previous)
        }
        tracked = nil
        latest = nil
        endedActivationKey = nil
        dismissedActivations.removeAll()
        isForeground = true
        logEvent("liveActivity.ended", routeKey: nil, fields: ["outcome": "identity_reset"])
    }

    // MARK: - Core application

    /// FIFO async gate for the state-mutating entry points. Held across every
    /// provider await, so a later entry sees the state the previous one left
    /// behind instead of interleaving with its start/end/update calls.
    private func acquireApply() async {
        if !applyIsHeld {
            applyIsHeld = true
            return
        }
        await withCheckedContinuation { applyWaiters.append($0) }
    }

    private func releaseApply() {
        if applyWaiters.isEmpty {
            applyIsHeld = false
        } else {
            applyWaiters.removeFirst().resume()
        }
    }

    private func applyLatest() async {
        guard let latest else { return }
        let projection = latest.projection

        guard preferences.liveActivitiesEnabled else {
            await disableLocked()
            return
        }
        guard await systemActivitiesEnabled else {
            await endTracked(immediate: true, outcome: "system_disabled")
            return
        }

        let state = Self.contentState(for: projection)
        upsertMetadata(for: projection)
        let activation = Self.activationKey(for: projection)

        if let tracked {
            let systemActivities = await provider.currentActivities()
            if !systemActivities.contains(where: { $0.id == tracked.activityId && $0.isActive }) {
                provider.cancelPushTokenObservation(activityId: tracked.activityId)
                rememberDismissed(routeKey: tracked.routeKey, activationKey: tracked.activationKey)
                self.tracked = nil
                notifyUnbound(tracked)
                logEvent(
                    "liveActivity.reconciled",
                    routeKey: tracked.routeKey,
                    fields: ["outcome": "system_dismissed"]
                )
            } else {
                await endSystemActivities(systemActivities, excluding: tracked.activityId)
                if tracked.routeKey != projection.routeKey || tracked.activationKey != activation {
                    let outcome = tracked.routeKey != projection.routeKey
                        ? "session_switch"
                        : "new_activation"
                    await endTracked(immediate: true, outcome: outcome)
                    guard !projection.phase.isTerminal,
                          !isDismissed(routeKey: projection.routeKey, activationKey: activation)
                    else { return }
                    await startActivity(projection: projection, state: state, activation: activation)
                    return
                }

                if tracked.hidesTitle != latest.hidesTitle {
                    await endTracked(immediate: true, outcome: "privacy_changed")
                    guard !projection.phase.isTerminal else { return }
                    await startActivity(projection: projection, state: state, activation: activation)
                    return
                }

                if projection.phase.isTerminal {
                    guard endedActivationKey != activation else { return }
                    await endTracked(immediate: false, state: state, outcome: "terminal")
                    endedActivationKey = activation
                    clearDismissed(routeKey: projection.routeKey)
                    return
                }

                if latest.remotePushEligible,
                   isForeground,
                   tracked.pushMode.canUpgradeToRemote {
                    await endTracked(immediate: true, state: state, outcome: "remote_upgrade")
                    await startActivity(projection: projection, state: state, activation: activation)
                    return
                }

                guard tracked.contentState != state else { return }
                await provider.update(
                    activityId: tracked.activityId,
                    state: state,
                    staleDate: staleDate(tracked)
                )
                self.tracked?.contentState = state
                logEvent(
                    "liveActivity.updated",
                    routeKey: projection.routeKey,
                    fields: ["outcome": "updated", "count": String(state.pendingCount)]
                )
                return
            }
        }

        // No tracked activity in memory: reconcile against the OS inventory so
        // an activity surviving relaunch or started via remote push-to-start is
        // adopted (or cleanly ended on terminal phase) instead of duplicated.
        let systemActivities = await provider.currentActivities()
        let activeMatching = systemActivities.filter {
            $0.isActive && $0.routeKey == projection.routeKey
        }

        if projection.phase.isTerminal {
            // Only a card whose immutable attributes already match the desired
            // privacy may remain for the graceful dismissal window. An older
            // title-visible card (including one adopted after relaunch or
            // push-to-start that this process never tracked) must be ended
            // immediately when hidden titles are on.
            if let existing = activeMatching.last(where: {
                $0.hidesTitleOnLockScreen == latest.hidesTitle
            }) {
                let dismissAt = clock().addingTimeInterval(Self.terminalDismissalWindow)
                provider.cancelPushTokenObservation(activityId: existing.id)
                await provider.end(
                    activityId: existing.id,
                    state: state,
                    dismissal: .after(dismissAt),
                    staleDate: staleDate(remoteUpdatesActive: latest.remotePushEligible)
                )
                await endOtherSystemActivities(
                    excluding: existing.id,
                    hidesTitleOnLockScreen: latest.hidesTitle
                )
                endedActivationKey = activation
                clearDismissed(routeKey: projection.routeKey)
                notifyUnbound(
                    hostId: existing.hostId,
                    sessionId: existing.sessionId,
                    routeKey: existing.routeKey,
                    startedAtUnixMs: projection.startedAtUnixMs
                )
                logEvent(
                    "liveActivity.ended",
                    routeKey: projection.routeKey,
                    fields: ["outcome": "terminal_adopted"]
                )
            } else {
                await endOtherSystemActivities(
                    excluding: nil,
                    onlyNonTerminal: true,
                    hidesTitleOnLockScreen: latest.hidesTitle
                )
            }
            return
        }

        if endedActivationKey == activation { return }
        if isDismissed(routeKey: projection.routeKey, activationKey: activation) { return }

        if let adopted = activeMatching.last(where: {
            $0.hidesTitleOnLockScreen == latest.hidesTitle
        }) {
            await endOtherSystemActivities(excluding: adopted.id)
            let pushMode: ActivityPushMode = latest.remotePushEligible ? .remoteActive : .localOnly
            tracked = Tracked(
                activityId: adopted.id,
                hostId: projection.session.hostId,
                sessionId: projection.session.sessionId,
                routeKey: projection.routeKey,
                startedAtUnixMs: projection.startedAtUnixMs,
                activationKey: activation,
                hidesTitle: latest.hidesTitle,
                contentState: state,
                pushMode: pushMode
            )
            endedActivationKey = nil
            clearDismissed(routeKey: projection.routeKey)
            observePushToken(activityId: adopted.id)
            if adopted.contentState != state {
                await provider.update(
                    activityId: adopted.id,
                    state: state,
                    staleDate: staleDate(remoteUpdatesActive: pushMode.usesRemoteStaleWindow)
                )
            }
            logEvent(
                "liveActivity.adopted",
                routeKey: projection.routeKey,
                fields: ["outcome": "adopted", "remote": pushMode.logValue]
            )
            return
        }

        await endOtherSystemActivities(excluding: nil)
        await startActivity(projection: projection, state: state, activation: activation)
    }

    /// Immediately ends any OS-known activities other than `excludedId`,
    /// enforcing the single-card invariant across relaunches and push-to-start.
    private func endOtherSystemActivities(
        excluding excludedId: String?,
        onlyNonTerminal: Bool = false,
        hidesTitleOnLockScreen: Bool? = nil
    ) async {
        let activities = await provider.currentActivities()
        await endSystemActivities(
            activities,
            excluding: excludedId,
            onlyNonTerminal: onlyNonTerminal,
            hidesTitleOnLockScreen: hidesTitleOnLockScreen
        )
    }

    private func endSystemActivities(
        _ activities: [LiveActivityRecord],
        excluding excludedId: String?,
        onlyNonTerminal: Bool = false,
        hidesTitleOnLockScreen: Bool? = nil
    ) async {
        let fallbackStale = staleDate(remoteUpdatesActive: false)
        for activity in activities where activity.id != excludedId {
            let privacyMismatch = hidesTitleOnLockScreen.map {
                $0 != activity.hidesTitleOnLockScreen
            } ?? false
            if onlyNonTerminal, !activity.isActive, !privacyMismatch { continue }
            provider.cancelPushTokenObservation(activityId: activity.id)
            await provider.end(
                activityId: activity.id,
                state: nil,
                dismissal: .immediate,
                staleDate: fallbackStale
            )
        }
    }

    private func startActivity(
        projection: ActivityProjection,
        state: SessionActivityContentState,
        activation: String
    ) async {
        // Activity.request is only legal in the active foreground scene; the
        // latest projection is retained and replayed on the next active entry.
        guard isForeground else { return }
        let hidesTitle = latest?.hidesTitle ?? false
        let remotePushEligible = latest?.remotePushEligible ?? false
        let request = LiveActivityRequest(
            hostId: projection.session.hostId,
            sessionId: projection.session.sessionId,
            routeKey: projection.routeKey,
            title: projection.title,
            workspaceLabel: projection.workspaceLabel,
            hostLabel: projection.hostLabel,
            agentLabel: projection.agentLabel,
            startedAt: clampedStartedAt(from: projection.startedAtUnixMs),
            hidesTitleOnLockScreen: hidesTitle,
            contentState: state,
            remotePushEligible: remotePushEligible,
            // The provider may fall back to a tokenless activity; the next
            // projection then rewrites the stale deadline with the local window.
            staleDate: staleDate(remoteUpdatesActive: remotePushEligible)
        )
        switch await provider.start(request) {
        case let .started(activityId, remoteUpdatesActive):
            guard !activityId.isEmpty else {
                logEvent(
                    "liveActivity.requested",
                    routeKey: projection.routeKey,
                    fields: ["outcome": "missing_identifier"]
                )
                return
            }
            let pushMode: ActivityPushMode = if remoteUpdatesActive {
                .remoteActive
            } else if remotePushEligible {
                .remoteRequested
            } else {
                .localOnly
            }
            tracked = Tracked(
                activityId: activityId,
                hostId: projection.session.hostId,
                sessionId: projection.session.sessionId,
                routeKey: projection.routeKey,
                startedAtUnixMs: projection.startedAtUnixMs,
                activationKey: activation,
                hidesTitle: hidesTitle,
                contentState: state,
                pushMode: pushMode
            )
            endedActivationKey = nil
            clearDismissed(routeKey: projection.routeKey)
            logEvent(
                "liveActivity.requested",
                routeKey: projection.routeKey,
                fields: [
                    "outcome": "started",
                    "count": "1",
                    "remote": pushMode.logValue,
                ]
            )
            observePushToken(activityId: activityId)
            if pushMode == .remoteRequested {
                // The `.token` request fell back to a tokenless activity: rewrite
                // the deadline to the local window so a card the Cloud cannot
                // refresh never looks fresh for the remote hour.
                await provider.update(
                    activityId: activityId,
                    state: state,
                    staleDate: staleDate(remoteUpdatesActive: false)
                )
            }
        case .disabled:
            logEvent("liveActivity.requested", routeKey: projection.routeKey, fields: ["outcome": "disabled"])
        case .unsupported:
            logEvent(
                "liveActivity.requested",
                routeKey: projection.routeKey,
                fields: ["outcome": "unsupported"]
            )
        case .failed:
            logEvent("liveActivity.requested", routeKey: projection.routeKey, fields: ["outcome": "failed"])
        }
    }

    private func endTracked(
        immediate: Bool,
        state: SessionActivityContentState? = nil,
        outcome: String
    ) async {
        guard let tracked else { return }
        let dismissal: LiveActivityDismissal = immediate
            ? .immediate
            : .after(clock().addingTimeInterval(Self.terminalDismissalWindow))
        provider.cancelPushTokenObservation(activityId: tracked.activityId)
        await provider.end(
            activityId: tracked.activityId,
            state: state,
            dismissal: dismissal,
            staleDate: staleDate(tracked)
        )
        self.tracked = nil
        notifyUnbound(tracked)
        logEvent("liveActivity.ended", routeKey: tracked.routeKey, fields: ["outcome": outcome])
    }

    /// Observe the activity's Cloud push token once ActivityKit publishes it.
    private func observePushToken(activityId: String) {
        provider.observePushTokenUpdates(activityId: activityId) { [weak self] data in
            let hex = data.map { String(format: "%02x", $0) }.joined()
            Task { @MainActor [weak self] in
                self?.pushTokenDidArrive(activityId: activityId, tokenHex: hex)
            }
        }
    }

    private func pushTokenDidArrive(activityId: String, tokenHex: String) {
        guard !tokenHex.isEmpty, let tracked, tracked.activityId == activityId else { return }
        onPushToken?(
            LiveActivityPushToken(
                hostId: tracked.hostId,
                sessionId: tracked.sessionId,
                routeKey: tracked.routeKey,
                tokenHex: tokenHex,
                startedAtUnixMs: tracked.startedAtUnixMs
            )
        )
        logEvent(
            "liveActivity.pushToken",
            routeKey: tracked.routeKey,
            fields: [
                // Token rotation replaces the previous Cloud binding; only the
                // byte length is ever recorded, never the token itself.
                "outcome": "registered",
                "bytes": String(tokenHex.count / 2),
            ]
        )
    }

    /// The activity no longer exists: unbind the Cloud push address.
    private func notifyUnbound(_ tracked: Tracked) {
        notifyUnbound(
            hostId: tracked.hostId,
            sessionId: tracked.sessionId,
            routeKey: tracked.routeKey,
            startedAtUnixMs: tracked.startedAtUnixMs
        )
    }

    private func notifyUnbound(
        hostId: String,
        sessionId: String,
        routeKey: String,
        startedAtUnixMs: Int64
    ) {
        onPushToken?(
            LiveActivityPushToken(
                hostId: hostId,
                sessionId: sessionId,
                routeKey: routeKey,
                tokenHex: "",
                startedAtUnixMs: startedAtUnixMs
            )
        )
    }

    private func isDismissed(routeKey: String, activationKey: String) -> Bool {
        dismissedActivations.contains {
            $0.routeKey == routeKey && $0.activationKey == activationKey
        }
    }

    private func rememberDismissed(routeKey: String, activationKey: String) {
        dismissedActivations.removeAll {
            $0.routeKey == routeKey && $0.activationKey == activationKey
        }
        dismissedActivations.append(
            DismissedActivation(routeKey: routeKey, activationKey: activationKey)
        )
        if dismissedActivations.count > Self.maximumDismissedActivations {
            dismissedActivations.removeFirst(
                dismissedActivations.count - Self.maximumDismissedActivations
            )
        }
    }

    private func clearDismissed(routeKey: String) {
        dismissedActivations.removeAll { $0.routeKey == routeKey }
    }

    // MARK: - Stale policy

    /// The coordinator owns the clock: the provider only writes the value into
    /// `ActivityContent`.
    private func staleDate(remoteUpdatesActive: Bool) -> Date {
        clock().addingTimeInterval(
            remoteUpdatesActive ? Self.remoteStaleWindow : Self.localStaleWindow
        )
    }

    private func staleDate(_ tracked: Tracked?) -> Date {
        staleDate(remoteUpdatesActive: tracked?.pushMode.usesRemoteStaleWindow ?? false)
    }

    // MARK: - Mapping

    static func contentState(for projection: ActivityProjection) -> SessionActivityContentState {
        SessionActivityContentState(
            phase: phaseValue(projection.phase),
            pendingCount: Int(projection.pendingCount),
            updatedAt: TimeInterval(projection.updatedAtUnixMs) / 1000
        )
    }

    static func phaseValue(_ phase: SessionActivityPhase) -> SessionActivityPhaseValue {
        switch phase {
        case .running: return .running
        case .awaitingApproval: return .awaitingApproval
        case .awaitingQuestion: return .awaitingQuestion
        case .completed: return .completed
        case .failed: return .failed
        }
    }

    /// One activation survives phase changes; a new turn (new `startedAt`) or a
    /// new session is a new activation.
    static func activationKey(for projection: ActivityProjection) -> String {
        "\(projection.routeKey):\(projection.startedAtUnixMs)"
    }

    private func clampedStartedAt(from startedAtUnixMs: Int64) -> Date {
        let now = clock()
        let raw = Date(timeIntervalSince1970: TimeInterval(startedAtUnixMs) / 1000)
        if raw > now || now.timeIntervalSince(raw) > Self.maximumActivityLifetime {
            return now
        }
        return raw
    }

    private func upsertMetadata(for projection: ActivityProjection) {
        try? metadataStore.upsert(
            routeKey: projection.routeKey,
            hostId: projection.session.hostId,
            sessionId: projection.session.sessionId,
            title: projection.title,
            workspaceLabel: projection.workspaceLabel,
            hostLabel: projection.hostLabel,
            agentLabel: projection.agentLabel
        )
    }

    // MARK: - Logging

    private func logEvent(
        _ event: String,
        routeKey: String?,
        fields: [String: String]
    ) {
        log.log(
            .info,
            .runtime,
            event,
            correlation: routeKey.map { String($0.prefix(8)) },
            fields: fields
        )
    }
}

private extension SessionActivityPhase {
    var isTerminal: Bool {
        self == .completed || self == .failed
    }
}
