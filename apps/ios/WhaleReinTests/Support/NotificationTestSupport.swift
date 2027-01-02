// Injected test doubles for the notification / Live Activity coordinators.
//
// These never touch `UNUserNotificationCenter` or ActivityKit: the spies record
// the calls the coordinators make, and the fixtures build Core's FFI records
// directly.

import Foundation
import UserNotifications
import WhaleReinMobile
@testable import WhaleRein

@MainActor
final class SpyNotificationCenter: NotificationCenterProviding {
    var status: UNAuthorizationStatus = .authorized
    var authorizationResult = true
    var authorizationError: Error?
    var addError: Error?

    private(set) var authorizationRequestCount = 0
    private(set) var addedRequests: [UNNotificationRequest] = []
    private(set) var removedPendingIdentifiers: [[String]] = []
    private(set) var removedDeliveredIdentifiers: [[String]] = []
    /// What the system would currently show in Notification Center / Lock
    /// Screen. Local posts are delivered immediately (trigger == nil); remote
    /// APNs copies are injected with `simulateRemoteDelivery`.
    private(set) var deliveredRequests: [UNNotificationRequest] = []
    private(set) var removeAllDeliveredCallCount = 0
    private(set) var badges: [Int] = []
    private(set) var delegateSetCount = 0
    private(set) weak var installedDelegate: UNUserNotificationCenterDelegate?

    func authorizationStatus() async -> UNAuthorizationStatus { status }

    func requestAuthorization(options: UNAuthorizationOptions) async throws -> Bool {
        _ = options
        authorizationRequestCount += 1
        if let authorizationError { throw authorizationError }
        return authorizationResult
    }

    func add(_ request: UNNotificationRequest) async throws {
        if let addError { throw addError }
        addedRequests.append(request)
        deliveredRequests.append(request)
    }

    /// Models a remote APNs notification the extension enriched and the system
    /// delivered without going through `add(_:)`.
    func simulateRemoteDelivery(
        identifier: String,
        userInfo: [AnyHashable: Any]
    ) {
        let content = UNMutableNotificationContent()
        content.userInfo = userInfo
        deliveredRequests.append(
            UNNotificationRequest(identifier: identifier, content: content, trigger: nil)
        )
    }

    func removePending(identifiers: [String]) {
        removedPendingIdentifiers.append(identifiers)
    }

    func removeDelivered(identifiers: [String]) {
        removedDeliveredIdentifiers.append(identifiers)
        let ids = Set(identifiers)
        deliveredRequests.removeAll { ids.contains($0.identifier) }
    }

    func removeAllDelivered() {
        removeAllDeliveredCallCount += 1
        deliveredRequests.removeAll()
    }

    func deliveredNotifications() async -> [DeliveredNotification] {
        deliveredRequests.compactMap { request in
            guard let routeKey = NotificationRoute.routeKey(
                from: request.content.userInfo
            ) else {
                return nil
            }
            let route = NotificationRoute(userInfo: request.content.userInfo)
            return DeliveredNotification(
                identifier: request.identifier,
                routeKey: routeKey,
                phase: route?.phase
            )
        }
    }

    func setBadge(_ count: Int) async {
        badges.append(count)
    }

    func setDelegate(_ delegate: UNUserNotificationCenterDelegate?) {
        delegateSetCount += 1
        installedDelegate = delegate
    }
}

@MainActor
final class FakeLiveActivityProvider: LiveActivityProviding {
    struct Update: Equatable {
        let id: String
        let state: SessionActivityContentState
        let staleDate: Date
    }

    struct End: Equatable {
        let id: String
        let state: SessionActivityContentState?
        let dismissal: LiveActivityDismissal
        let staleDate: Date

        var immediate: Bool { dismissal == .immediate }
    }

    var supported = true
    var activitiesEnabled = true
    /// Optional non-started override (`.disabled`, `.unsupported`, `.failed`).
    /// When nil, `start` returns `.started(activityId:)`.
    var forcedStartFailure: LiveActivityStartResult?
    /// Overrides the `remoteUpdatesActive` flag reported by `start`. Nil mirrors
    /// the request's `remotePushEligible`, which models a successful `.token`
    /// request; false models the provider falling back to a tokenless activity.
    var remoteUpdatesActiveOnStart: Bool?
    /// When false, a `.token` activity starts with `hasPushToken == false`,
    /// modeling the real ActivityKit window before APNs delivers the initial
    /// push token asynchronously.
    var deliversPushTokenImmediatelyOnStart = true
    /// When false, `start` returns `.started(activityId: "")` to prove the
    /// coordinator refuses to track a phantom activity.
    var exposesStartedIdentifier = true
    /// Pre-seeded system activity IDs (for example a lingering ended activity)
    /// placed after newly started ones to verify the coordinator tracks the
    /// exact returned ID rather than `.last`.
    var extraTrailingActiveIds: [String] = []
    /// Test gates: suspend `start` or `activeActivityIds` so a second
    /// coordinator entry point can interleave with the suspended provider call.
    var startGateEnabled = false
    var activeIdsGateEnabled = false

    private(set) var startRequests: [LiveActivityRequest] = []
    private(set) var updates: [Update] = []
    private(set) var ends: [End] = []
    private(set) var endAllCalls: [Bool] = []
    /// Stale deadline passed with every `endAll` call, parallel to `endAllCalls`.
    private(set) var endAllStaleDates: [Date] = []

    private var activeIds: [String] = []
    private var records: [LiveActivityRecord] = []
    private var sequence = 0
    private var startArrivals = 0
    private var startArrivalWaiters: [CheckedContinuation<Void, Never>] = []
    private var startReleaseWaiters: [CheckedContinuation<Void, Never>] = []
    private var activeIdsArrivals = 0
    private var activeIdsArrivalWaiters: [CheckedContinuation<Void, Never>] = []
    private var activeIdsReleaseWaiters: [CheckedContinuation<Void, Never>] = []

    func isSupported() -> Bool { supported }

    func areActivitiesEnabled() async -> Bool { activitiesEnabled }

    func start(_ request: LiveActivityRequest) async -> LiveActivityStartResult {
        startRequests.append(request)
        if startGateEnabled {
            startArrivals += 1
            let waiters = startArrivalWaiters
            startArrivalWaiters.removeAll()
            for waiter in waiters { waiter.resume() }
            await withCheckedContinuation { startReleaseWaiters.append($0) }
        }
        if let forcedStartFailure { return forcedStartFailure }
        sequence += 1
        guard exposesStartedIdentifier else {
            return .started(activityId: "", remoteUpdatesActive: false)
        }
        let id = "activity-\(sequence)"
        activeIds.append(id)
        let remoteActive = remoteUpdatesActiveOnStart ?? request.remotePushEligible
        records.append(LiveActivityRecord(
            id: id,
            hostId: request.hostId,
            sessionId: request.sessionId,
            routeKey: request.routeKey,
            hidesTitleOnLockScreen: request.hidesTitleOnLockScreen,
            isActive: true,
            contentState: request.contentState,
            hasPushToken: remoteActive && deliversPushTokenImmediatelyOnStart
        ))
        return .started(
            activityId: id,
            remoteUpdatesActive: remoteActive
        )
    }

    func update(
        activityId: String,
        state: SessionActivityContentState,
        staleDate: Date
    ) async {
        updates.append(Update(id: activityId, state: state, staleDate: staleDate))
        if let idx = records.firstIndex(where: { $0.id == activityId }) {
            records[idx].contentState = state
        }
    }

    func end(
        activityId: String,
        state: SessionActivityContentState?,
        dismissal: LiveActivityDismissal,
        staleDate: Date
    ) async {
        ends.append(
            End(id: activityId, state: state, dismissal: dismissal, staleDate: staleDate)
        )
        activeIds.removeAll { $0 == activityId }
        records.removeAll { $0.id == activityId }
        // Mirror the real provider: an ended activity can no longer publish tokens.
        pushTokenHandlers.removeValue(forKey: activityId)
    }

    func endAll(immediate: Bool, staleDate: Date) async {
        endAllCalls.append(immediate)
        endAllStaleDates.append(staleDate)
        activeIds.removeAll()
        records.removeAll()
        pushTokenHandlers.removeAll()
    }

    func activeActivityIds() async -> [String] {
        // Read the system inventory at call time, then optionally suspend
        // before answering, like a real ActivityKit query crossing an actor
        // boundary while the app keeps processing newer projections.
        let snapshot = activeIds + extraTrailingActiveIds
        if activeIdsGateEnabled {
            activeIdsArrivals += 1
            let waiters = activeIdsArrivalWaiters
            activeIdsArrivalWaiters.removeAll()
            for waiter in waiters { waiter.resume() }
            await withCheckedContinuation { activeIdsReleaseWaiters.append($0) }
        }
        return snapshot
    }

    func currentActivities() async -> [LiveActivityRecord] {
        records
    }

    /// Seeds a pre-existing OS activity (for example one surviving a relaunch
    /// or started remotely via iOS 18 push-to-start).
    func seedSystemActivity(_ record: LiveActivityRecord) {
        records.append(record)
        if record.isActive, !activeIds.contains(record.id) {
            activeIds.append(record.id)
        }
    }

    /// Suspends until a gated `start` has recorded its request and reached the
    /// gate, without assuming how many main-actor hops the caller needs.
    func waitForStart() async {
        if startArrivals > 0 { return }
        await withCheckedContinuation { continuation in
            if startArrivals > 0 {
                continuation.resume()
            } else {
                startArrivalWaiters.append(continuation)
            }
        }
    }

    func releaseStart() {
        let waiters = startReleaseWaiters
        startReleaseWaiters.removeAll()
        for waiter in waiters { waiter.resume() }
    }

    func waitForActiveIdsQuery() async {
        if activeIdsArrivals > 0 { return }
        await withCheckedContinuation { continuation in
            if activeIdsArrivals > 0 {
                continuation.resume()
            } else {
                activeIdsArrivalWaiters.append(continuation)
            }
        }
    }

    func releaseActiveIds() {
        let waiters = activeIdsReleaseWaiters
        activeIdsReleaseWaiters.removeAll()
        for waiter in waiters { waiter.resume() }
    }

    // MARK: - Push-token observation

    private(set) var pushTokenObservationIds: [String] = []
    private(set) var cancelledPushTokenObservationIds: [String] = []
    private(set) var pushToStartObservationCount = 0
    private var pushTokenHandlers: [String: (Data) -> Void] = [:]
    private var pushToStartHandlers: [(Data) -> Void] = []

    func observePushTokenUpdates(activityId: String, _ handler: @escaping @Sendable (Data) -> Void) {
        pushTokenObservationIds.append(activityId)
        pushTokenHandlers[activityId] = handler
    }

    func cancelPushTokenObservation(activityId: String) {
        cancelledPushTokenObservationIds.append(activityId)
        pushTokenHandlers.removeValue(forKey: activityId)
    }

    func observePushToStartTokenUpdates(_ handler: @escaping @Sendable (Data) -> Void) {
        pushToStartObservationCount += 1
        pushToStartHandlers.append(handler)
    }

    /// Simulates ActivityKit publishing an activity push token.
    func emitPushToken(activityId: String, token: Data) {
        pushTokenHandlers[activityId]?(token)
    }

    /// Simulates ActivityKit publishing the push-to-start token.
    func emitPushToStartToken(_ token: Data) {
        for handler in pushToStartHandlers { handler(token) }
    }

    /// Simulates the user dismissing the activity in the system UI.
    func simulateSystemDismissAll() {
        activeIds.removeAll()
        records.removeAll()
    }
}

enum NotificationTestSupport {
    static func makeDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("NotificationTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    @MainActor
    static func makePreferences() -> (NotificationPreferencesStore, UserDefaults, String) {
        let suiteName = "whalerein.tests.notifications.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName) ?? .standard
        defaults.removePersistentDomain(forName: suiteName)
        return (NotificationPreferencesStore(defaults: defaults), defaults, suiteName)
    }

    static func makeMetadataStore(
        in directory: URL,
        instanceId: String = "test-instance"
    ) -> NotificationMetadataStore {
        NotificationMetadataStore(
            containerURL: directory,
            instanceId: instanceId,
            clock: { Date(timeIntervalSince1970: 1_700_000_000) }
        )
    }

    static func makeLog(in directory: URL) -> AppLog {
        AppLog(store: AppLogStore(directory: directory), appVersion: "test")
    }

    /// Flushes the log and returns everything the store persisted.
    static func capturedLogText(_ log: AppLog) throws -> String {
        log.flush()
        let urls = [log.store.currentURL, log.store.rotatedURL]
        return try urls.compactMap { url -> String? in
            guard FileManager.default.fileExists(atPath: url.path) else { return nil }
            return try String(contentsOf: url, encoding: .utf8)
        }.joined(separator: "\n")
    }

    static func sessionRef(hostId: String = "host-1", sessionId: String = "session-1") -> SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    static func alert(
        eventId: String = "event-1",
        phase: SessionActivityPhase,
        hostId: String = "host-1",
        sessionId: String = "session-1",
        routeKey: String = "0123456789abcdef0123456789abcdef",
        title: String = "Fix the failing build",
        hostLabel: String = "MacBook",
        agentLabel: String? = "DSH",
        occurredAtUnixMs: Int64 = 1_700_000_000_000
    ) -> SessionAlertEvent {
        SessionAlertEvent(
            eventId: eventId,
            session: sessionRef(hostId: hostId, sessionId: sessionId),
            routeKey: routeKey,
            phase: phase,
            title: title,
            hostLabel: hostLabel,
            agentLabel: agentLabel,
            occurredAtUnixMs: occurredAtUnixMs
        )
    }

    static func projection(
        phase: SessionActivityPhase,
        routeKey: String = "0123456789abcdef0123456789abcdef",
        hostId: String = "host-1",
        sessionId: String = "session-1",
        startedAtUnixMs: Int64 = 1_700_000_000_000,
        updatedAtUnixMs: Int64 = 1_700_000_000_000,
        pendingCount: UInt32 = 0,
        title: String = "Fix the failing build",
        workspaceLabel: String? = "whalerein",
        hostLabel: String = "MacBook",
        agentLabel: String? = "DSH"
    ) -> ActivityProjection {
        ActivityProjection(
            session: sessionRef(hostId: hostId, sessionId: sessionId),
            routeKey: routeKey,
            phase: phase,
            startedAtUnixMs: startedAtUnixMs,
            updatedAtUnixMs: updatedAtUnixMs,
            pendingCount: pendingCount,
            title: title,
            workspaceLabel: workspaceLabel,
            hostLabel: hostLabel,
            agentLabel: agentLabel
        )
    }
}
