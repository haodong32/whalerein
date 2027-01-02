// Native Live Activity seam.
//
// `SessionActivityAttributes` only exists on platforms that import ActivityKit,
// so the seam itself is expressed with an app-side request value. The real
// adapter maps that request onto the shared ActivityKit attributes inside the
// gated block; every ActivityKit symbol stays inside
// `#if canImport(ActivityKit) && !targetEnvironment(macCatalyst)`, and the
// unsupported stub is what Catalyst and other platforms compile.
//
// Phase 3: the provider requests a `pushType: .token` activity whenever the
// caller says remote pushes are eligible, reports whether remote updates are
// actually active, and takes the stale deadline from its caller (it never reads
// the clock itself). The observation of activity push tokens has an explicit
// cancellation seam so a dismissed activity cannot leak a task.

import Foundation

enum LiveActivityStartResult: Equatable, Sendable {
    /// `remoteUpdatesActive` is true only when the OS accepted the
    /// `pushType: .token` request, so the coordinator can pick the stale policy
    /// (remote refresh window vs local-only window).
    case started(activityId: String, remoteUpdatesActive: Bool)
    case disabled
    case unsupported
    case failed
}

enum LiveActivityDismissal: Equatable, Sendable {
    case immediate
    case after(Date)
}

/// Lightweight snapshot of one ActivityKit activity currently known to the OS.
struct LiveActivityRecord: Equatable, Sendable {
    var id: String
    var hostId: String
    var sessionId: String
    var routeKey: String
    var hidesTitleOnLockScreen: Bool
    var isActive: Bool
    var contentState: SessionActivityContentState
    /// True when the OS activity currently holds an APNs push token (created
    /// with `pushType: .token`). False for tokenless local-only activities.
    var hasPushToken: Bool = false
}

/// Everything the OS layer needs to request one Live Activity. It is a plain
/// value so the seam has no ActivityKit type in its signature.
struct LiveActivityRequest: Equatable, Sendable {
    var hostId: String
    var sessionId: String
    var routeKey: String
    var title: String
    var workspaceLabel: String?
    var hostLabel: String
    var agentLabel: String?
    var startedAt: Date
    var hidesTitleOnLockScreen: Bool
    var contentState: SessionActivityContentState
    /// True when the app can receive remote pushes for this activity (Cloud
    /// instance, system permission granted and the push registration ready).
    /// The provider then requests the activity with `pushType: .token` and
    /// falls back to a tokenless request when that fails.
    var remotePushEligible: Bool
    /// Absolute stale deadline for the initial content. The coordinator computes
    /// it from its injected clock and the chosen remote/local policy.
    var staleDate: Date
}

@MainActor
protocol LiveActivityProviding: AnyObject {
    func isSupported() -> Bool
    func areActivitiesEnabled() async -> Bool
    func start(_ request: LiveActivityRequest) async -> LiveActivityStartResult
    func update(
        activityId: String,
        state: SessionActivityContentState,
        staleDate: Date
    ) async
    func end(
        activityId: String,
        state: SessionActivityContentState?,
        dismissal: LiveActivityDismissal,
        staleDate: Date
    ) async
    func endAll(immediate: Bool, staleDate: Date) async
    func activeActivityIds() async -> [String]
    /// Current ActivityKit activities known to the OS, used as the source of
    /// truth for single-card reconciliation and adoption after relaunch or
    /// remote push-to-start.
    func currentActivities() async -> [LiveActivityRecord]
    /// Observe the APNs push token of one activity (Phase 3 remote updates).
    func observePushTokenUpdates(activityId: String, _ handler: @escaping @Sendable (Data) -> Void)
    /// Stop observing one activity's push token. Idempotent; every end path and
    /// a system swipe-away must call it so the observation task cannot leak.
    func cancelPushTokenObservation(activityId: String)
    /// Observe the iOS 18 push-to-start token for this app (app-wide).
    func observePushToStartTokenUpdates(_ handler: @escaping @Sendable (Data) -> Void)
}

/// Stub for Mac Catalyst and any platform without ActivityKit. It reports
/// unsupported so the coordinator never tracks a phantom activity.
@MainActor
final class UnsupportedLiveActivityProvider: LiveActivityProviding {
    func isSupported() -> Bool { false }

    func areActivitiesEnabled() async -> Bool { false }

    func start(_ request: LiveActivityRequest) async -> LiveActivityStartResult {
        _ = request
        return .unsupported
    }

    func update(
        activityId: String,
        state: SessionActivityContentState,
        staleDate: Date
    ) async {
        _ = activityId
        _ = state
        _ = staleDate
    }

    func end(
        activityId: String,
        state: SessionActivityContentState?,
        dismissal: LiveActivityDismissal,
        staleDate: Date
    ) async {
        _ = activityId
        _ = state
        _ = dismissal
        _ = staleDate
    }

    func endAll(immediate: Bool, staleDate: Date) async {
        _ = immediate
        _ = staleDate
    }

    func activeActivityIds() async -> [String] { [] }

    func currentActivities() async -> [LiveActivityRecord] { [] }

    func observePushTokenUpdates(activityId: String, _ handler: @escaping @Sendable (Data) -> Void) {
        _ = activityId
        _ = handler
    }

    func cancelPushTokenObservation(activityId: String) {
        _ = activityId
    }

    func observePushToStartTokenUpdates(_ handler: @escaping @Sendable (Data) -> Void) {
        _ = handler
    }
}

enum LiveActivityProviderFactory {
    @MainActor
    static func makeDefault() -> any LiveActivityProviding {
        #if canImport(ActivityKit) && !targetEnvironment(macCatalyst)
        return ActivityKitLiveActivityProvider()
        #else
        return UnsupportedLiveActivityProvider()
        #endif
    }
}

#if canImport(ActivityKit) && !targetEnvironment(macCatalyst)
import ActivityKit

@MainActor
final class ActivityKitLiveActivityProvider: LiveActivityProviding {
    func isSupported() -> Bool { true }

    func areActivitiesEnabled() async -> Bool {
        ActivityAuthorizationInfo().areActivitiesEnabled
    }

    func start(_ request: LiveActivityRequest) async -> LiveActivityStartResult {
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return .disabled }
        let attributes = SessionActivityAttributes(
            hostId: request.hostId,
            sessionId: request.sessionId,
            routeKey: request.routeKey,
            title: request.title,
            workspaceLabel: request.workspaceLabel,
            hostLabel: request.hostLabel,
            agentLabel: request.agentLabel,
            startedAt: request.startedAt,
            hidesTitleOnLockScreen: request.hidesTitleOnLockScreen
        )
        let content = ActivityContent(state: request.contentState, staleDate: request.staleDate)

        if request.remotePushEligible {
            do {
                let activity = try Activity.request(
                    attributes: attributes,
                    content: content,
                    pushType: .token
                )
                return .started(activityId: activity.id, remoteUpdatesActive: true)
            } catch {
                // Losing the card entirely is worse than losing remote updates:
                // retry without push support so the local Live Activity survives.
            }
            if let activity = try? Activity.request(
                attributes: attributes,
                content: content,
                pushType: nil
            ) {
                return .started(activityId: activity.id, remoteUpdatesActive: false)
            }
            return .failed
        }

        do {
            let activity = try Activity.request(
                attributes: attributes,
                content: content,
                pushType: nil
            )
            return .started(activityId: activity.id, remoteUpdatesActive: false)
        } catch {
            return .failed
        }
    }

    func update(
        activityId: String,
        state: SessionActivityContentState,
        staleDate: Date
    ) async {
        guard let activity = activity(id: activityId) else { return }
        await activity.update(ActivityContent(state: state, staleDate: staleDate))
    }

    func end(
        activityId: String,
        state: SessionActivityContentState?,
        dismissal: LiveActivityDismissal,
        staleDate: Date
    ) async {
        guard let activity = activity(id: activityId) else { return }
        let finalState = state ?? activity.content.state
        let content = ActivityContent(state: finalState, staleDate: staleDate)
        let policy: ActivityUIDismissalPolicy
        switch dismissal {
        case .immediate:
            policy = .immediate
        case let .after(date):
            policy = .after(date)
        }
        cancelPushTokenObservation(activityId: activityId)
        await activity.end(content, dismissalPolicy: policy)
    }

    func endAll(immediate: Bool, staleDate: Date) async {
        for activity in Activity<SessionActivityAttributes>.activities {
            cancelPushTokenObservation(activityId: activity.id)
            let content = ActivityContent(state: activity.content.state, staleDate: staleDate)
            await activity.end(content, dismissalPolicy: immediate ? .immediate : .default)
        }
    }

    func activeActivityIds() async -> [String] {
        Activity<SessionActivityAttributes>.activities.map(\.id)
    }

    func currentActivities() async -> [LiveActivityRecord] {
        Activity<SessionActivityAttributes>.activities.map { activity in
            LiveActivityRecord(
                id: activity.id,
                hostId: activity.attributes.hostId,
                sessionId: activity.attributes.sessionId,
                routeKey: activity.attributes.routeKey,
                hidesTitleOnLockScreen: activity.attributes.hidesTitleOnLockScreen,
                isActive: activity.activityState == .active || activity.activityState == .stale,
                contentState: activity.content.state,
                hasPushToken: activity.pushToken != nil
            )
        }
    }

    // MARK: - Push tokens

    /// Observation tasks keyed by activity id. The first token of an activity is
    /// its Cloud push address; later tokens replace it.
    private var pushTokenTasks: [String: Task<Void, Never>] = [:]
    private var pushToStartTask: Task<Void, Never>?
    private var pushToStartHandler: (@Sendable (Data) -> Void)?
    private var lastPushToStartToken: Data?

    func observePushTokenUpdates(activityId: String, _ handler: @escaping @Sendable (Data) -> Void) {
        guard pushTokenTasks[activityId] == nil, let activity = activity(id: activityId) else {
            return
        }
        pushTokenTasks[activityId] = Task {
            for await token in activity.pushTokenUpdates {
                handler(token)
            }
        }
    }

    func cancelPushTokenObservation(activityId: String) {
        pushTokenTasks.removeValue(forKey: activityId)?.cancel()
    }

    func observePushToStartTokenUpdates(_ handler: @escaping @Sendable (Data) -> Void) {
        pushToStartHandler = handler
        if let lastPushToStartToken {
            handler(lastPushToStartToken)
        }
        guard pushToStartTask == nil else { return }
        pushToStartTask = Task { [weak self] in
            for await token in Activity<SessionActivityAttributes>.pushToStartTokenUpdates {
                guard let self else { break }
                self.lastPushToStartToken = token
                self.pushToStartHandler?(token)
            }
        }
    }

    private func activity(id: String) -> Activity<SessionActivityAttributes>? {
        Activity<SessionActivityAttributes>.activities.first { $0.id == id }
    }
}
#endif
