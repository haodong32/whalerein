// Live Activity coordinator: single focus, foreground-only requests, update vs
// restart, terminal end, disable/reconcile/identity reset and log redaction.

import Foundation
import WhaleReinMobile
import XCTest
@testable import WhaleRein

@MainActor
final class SessionLiveActivityCoordinatorTests: XCTestCase {
    private var directory: URL!
    private var provider: FakeLiveActivityProvider!
    private var preferences: NotificationPreferencesStore!
    private var defaults: UserDefaults!
    private var pushModeStore: LiveActivityPushModeStore!
    private var metadataStore: NotificationMetadataStore!
    private var log: AppLog!
    private var coordinator: SessionLiveActivityCoordinator!
    private var suiteName: String!
    /// Forwarded bind/unbind tokens, in order.
    private var forwarded: [LiveActivityPushToken] = []
    /// Forwarded iOS 18 push-to-start tokens.
    private var pushToStart: [String] = []

    override func setUpWithError() throws {
        directory = try NotificationTestSupport.makeDirectory()
        (preferences, defaults, suiteName) = NotificationTestSupport.makePreferences()
        pushModeStore = LiveActivityPushModeStore(defaults: defaults)
        provider = FakeLiveActivityProvider()
        metadataStore = NotificationTestSupport.makeMetadataStore(in: directory)
        log = NotificationTestSupport.makeLog(in: directory)
        coordinator = makeCoordinator()
    }

    override func tearDownWithError() throws {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: directory)
        directory = nil
        provider = nil
        preferences = nil
        defaults = nil
        pushModeStore = nil
        metadataStore = nil
        log = nil
        coordinator = nil
        suiteName = nil
    }

    private func makeCoordinator() -> SessionLiveActivityCoordinator {
        SessionLiveActivityCoordinator(
            provider: provider,
            preferences: preferences,
            metadataStore: metadataStore,
            log: log,
            clock: { Date(timeIntervalSince1970: 1_700_000_000) },
            pushModeStore: LiveActivityPushModeStore(defaults: defaults),
            onPushToken: { [weak self] token in self?.forwarded.append(token) },
            onPushToStartToken: { [weak self] hex in self?.pushToStart.append(hex) }
        )
    }

    private func drainMainActor() async {
        for _ in 0..<5 {
            await Task.yield()
        }
    }

    private let fixedNow = Date(timeIntervalSince1970: 1_700_000_000)

    private func running(
        routeKey: String = "0123456789abcdef0123456789abcdef",
        sessionId: String = "session-1",
        startedAtUnixMs: Int64 = 1_700_000_000_000,
        title: String = "Fix the failing build",
        agentLabel: String? = "DSH"
    ) -> ActivityProjection {
        NotificationTestSupport.projection(
            phase: .running,
            routeKey: routeKey,
            sessionId: sessionId,
            startedAtUnixMs: startedAtUnixMs,
            title: title,
            agentLabel: agentLabel
        )
    }

    // MARK: - Single focus

    func testStartsOneActivityForRunningProjection() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)

        XCTAssertEqual(provider.startRequests.count, 1)
        let request = try XCTUnwrap(provider.startRequests.first)
        XCTAssertEqual(request.routeKey, "0123456789abcdef0123456789abcdef")
        XCTAssertEqual(request.hostId, "host-1")
        XCTAssertEqual(request.sessionId, "session-1")
        XCTAssertEqual(request.title, "Fix the failing build")
        XCTAssertEqual(request.contentState.phase, .running)
        XCTAssertEqual(request.startedAt, Date(timeIntervalSince1970: 1_700_000_000))
        XCTAssertEqual(coordinator.currentSessionKey, request.routeKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds.count, 1)
    }

    func testSessionSwitchEndsPreviousImmediatelyBeforeStartingNext() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        let second = running(
            routeKey: "22222222222222222222222222222222",
            sessionId: "session-2",
            startedAtUnixMs: 1_700_000_001_000
        )
        await coordinator.apply(projection: second, hidesTitleOnLockScreen: false)

        XCTAssertEqual(provider.startRequests.count, 2)
        let immediateEnds = provider.ends.filter(\.immediate)
        XCTAssertEqual(immediateEnds.count, 1, "session switch ends the previous focus immediately")
        XCTAssertEqual(immediateEnds.first?.id, "activity-1")
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds.count, 1)
    }

    // MARK: - Foreground requests only

    func testNoRequestWhileBackgroundedUntilActive() async {
        await coordinator.sceneDidLeaveForeground()
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertTrue(provider.startRequests.isEmpty, "Activity.request needs the active scene")

        await coordinator.sceneDidBecomeActive()
        XCTAssertEqual(provider.startRequests.count, 1)
    }

    func testUpdateWhileBackgroundedIsAllowed() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.sceneDidLeaveForeground()
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(provider.startRequests.count, 1)
        XCTAssertEqual(provider.updates.count, 1)
    }

    // MARK: - Update vs restart

    func testPhaseChangeUpdatesInPlace() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 2),
            hidesTitleOnLockScreen: false
        )

        XCTAssertEqual(provider.startRequests.count, 1, "one activation keeps one activity")
        XCTAssertEqual(provider.updates.count, 1)
        XCTAssertEqual(provider.updates.first?.state.phase, .awaitingApproval)
        XCTAssertEqual(provider.updates.first?.state.pendingCount, 2)
    }

    func testIdenticalProjectionDoesNotUpdateTwice() async {
        let projection = running()
        await coordinator.apply(projection: projection, hidesTitleOnLockScreen: false)
        await coordinator.apply(projection: projection, hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.updates.count, 0)
        XCTAssertEqual(provider.startRequests.count, 1)
    }

    func testTerminalPhaseEndsWithFiveMinuteDismissalWindowAndFinalState() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .completed),
            hidesTitleOnLockScreen: false
        )

        XCTAssertEqual(provider.updates.count, 0, "terminal state is passed directly to end")
        let end = try XCTUnwrap(provider.ends.last)
        XCTAssertEqual(end.id, "activity-1")
        XCTAssertEqual(end.state?.phase, .completed)
        XCTAssertEqual(
            end.dismissal,
            .after(Date(timeIntervalSince1970: 1_700_000_000 + 300))
        )
        XCTAssertNil(coordinator.currentSessionKey)
    }

    func testStartTracksReturnedIdentifierEvenWithTrailingSystemActivities() async throws {
        provider.extraTrailingActiveIds = ["stale-lingering-activity"]
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false
        )

        let update = try XCTUnwrap(provider.updates.first)
        XCTAssertEqual(update.id, "activity-1", "must track the exact id returned by start")
    }

    func testChangingLockScreenPrivacyRestartsTrackedActivity() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: true)

        XCTAssertEqual(provider.ends.count, 1)
        XCTAssertEqual(provider.ends.first?.id, "activity-1")
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
        XCTAssertEqual(provider.startRequests.count, 2)
        XCTAssertEqual(provider.startRequests.last?.hidesTitleOnLockScreen, true)
    }

    func testPrivacyChangeOnTerminalProjectionEndsImmediatelyWithoutRestart() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        // The turn completes in the same coalesced update that enables the
        // privacy switch. The immutable attributes still hold the old title, so
        // the card must be removed immediately instead of lingering under the
        // previous title for the terminal dismissal window.
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .completed),
            hidesTitleOnLockScreen: true
        )

        XCTAssertEqual(provider.ends.count, 1)
        XCTAssertEqual(
            provider.ends.first?.dismissal,
            .immediate,
            "a title must never stay visible after the user turns privacy on"
        )
        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "a terminal projection has nothing to re-request under the new attributes"
        )
        XCTAssertNil(coordinator.currentSessionKey)
    }

    func testPrivacyChangeWithClearedProjectionEndsImmediately() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        // Closing the conversation and enabling the privacy switch coalesce
        // into one update: the card must not keep showing the old title for
        // the graceful-dismissal window.
        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: true)

        XCTAssertEqual(provider.ends.count, 1)
        XCTAssertEqual(
            provider.ends.first?.dismissal,
            .immediate,
            "a title must never stay visible after the user turns privacy on"
        )
        XCTAssertNil(coordinator.currentSessionKey)
    }

    func testUntrackedTerminalProjectionWithPrivacyOnEndsOldTitleCardImmediately() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "old-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: completed, hidesTitleOnLockScreen: true)

        XCTAssertTrue(provider.startRequests.isEmpty)
        XCTAssertEqual(provider.ends.map(\.id), ["old-title-card"])
        XCTAssertEqual(
            provider.ends.first?.dismissal,
            .immediate,
            "an untracked old-attributes card must not linger after terminal privacy change"
        )
    }

    func testUntrackedDismissalWindowOldTitleCardEndsImmediatelyWhenPrivacyTurnsOn() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "lingering-old-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: false,
            contentState: SessionActivityContentState(
                phase: .completed,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: true)

        XCTAssertEqual(provider.ends.map(\.id), ["lingering-old-title-card"])
        XCTAssertEqual(
            provider.ends.first?.dismissal,
            .immediate,
            "a cleared projection must purge an ended old-title card still in dismissal"
        )
    }

    func testClearedProjectionWithPrivacyFlipKeepsAlreadyPrivateDismissalCard() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "already-private-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: true,
            isActive: false,
            contentState: SessionActivityContentState(
                phase: .completed,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: true)

        XCTAssertEqual(
            provider.ends.map(\.id),
            ["activity-1"],
            "only the tracked old-title card ends; an already-private card in its dismissal window stays"
        )
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
    }

    func testTerminalProjectionWithPrivacyOnEndsInactiveOldTitleDismissalCard() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "inactive-old-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: false,
            contentState: SessionActivityContentState(
                phase: .completed,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: completed, hidesTitleOnLockScreen: true)

        XCTAssertTrue(provider.startRequests.isEmpty)
        XCTAssertEqual(provider.ends.map(\.id), ["inactive-old-title-card"])
        XCTAssertEqual(
            provider.ends.first?.dismissal,
            .immediate,
            "terminal privacy change must purge an inactive old-title card still dismissing"
        )
    }

    func testTerminalProjectionWithPrivacyOnKeepsInactiveHiddenTitleDismissalCard() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "inactive-private-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: true,
            isActive: false,
            contentState: SessionActivityContentState(
                phase: .completed,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: completed, hidesTitleOnLockScreen: true)

        XCTAssertTrue(provider.startRequests.isEmpty)
        XCTAssertTrue(
            provider.ends.isEmpty,
            "an inactive card whose attributes already hide titles keeps its dismissal window"
        )
    }

    func testClearedProjectionWithTrackedPrivateCardStillPurgesLingeringOldTitleCard() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: true)
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "lingering-old-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: false,
            contentState: SessionActivityContentState(
                phase: .completed,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: true)

        XCTAssertEqual(provider.ends.map(\.id), ["activity-1", "lingering-old-title-card"])
        XCTAssertTrue(provider.ends.allSatisfy { $0.dismissal == .immediate })
    }

    func testTerminalProjectionWithPrivacyOnKeepsOnlyMatchingHiddenTitleCard() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "hidden-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: true,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 100
            )
        ))
        provider.seedSystemActivity(LiveActivityRecord(
            id: "old-title-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 200
            )
        ))

        await coordinator.apply(projection: completed, hidesTitleOnLockScreen: true)

        let oldTitleEnd = provider.ends.first { $0.id == "old-title-card" }
        let hiddenEnd = provider.ends.first { $0.id == "hidden-title-card" }
        XCTAssertEqual(
            oldTitleEnd?.dismissal,
            .immediate,
            "the old-attributes card must be removed immediately"
        )
        XCTAssertNotNil(hiddenEnd, "the matching hidden-title card is adopted for dismissal")
        XCTAssertEqual(
            hiddenEnd?.dismissal,
            .after(Date(timeIntervalSince1970: 1_700_000_000 + 300)),
            "only the matching private card keeps the terminal dismissal window"
        )
        XCTAssertEqual(hiddenEnd?.state?.phase, .completed)
    }

    func testNewTurnAfterTerminalStartsNewActivity() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .completed),
            hidesTitleOnLockScreen: false
        )
        await coordinator.apply(
            projection: running(startedAtUnixMs: 1_700_000_100_000),
            hidesTitleOnLockScreen: false
        )

        XCTAssertEqual(provider.startRequests.count, 2)
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds.count, 1)
    }

    func testSwitchingToAlreadyTerminalSessionDoesNotStartTerminalActivity() async {
        // Session A is tracked while it runs.
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 1)

        // The user opens session B, whose turn already completed before it was
        // focused. A terminal projection has nothing to render, so only the
        // previous focus ends.
        let completedB = NotificationTestSupport.projection(
            phase: .completed,
            routeKey: "22222222222222222222222222222222",
            sessionId: "session-2",
            startedAtUnixMs: 1_700_000_001_000
        )
        await coordinator.apply(projection: completedB, hidesTitleOnLockScreen: false)
        await coordinator.apply(projection: completedB, hidesTitleOnLockScreen: false)

        XCTAssertEqual(provider.ends.map(\.id), ["activity-1"])
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "opening an already-completed session must not create a Live Activity"
        )
        XCTAssertNil(coordinator.currentSessionKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(activeIds.isEmpty)
    }

    // MARK: - Disable / reconcile / identity

    func testDisableEndsEverythingImmediately() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        preferences.liveActivitiesEnabled = false
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)

        XCTAssertEqual(provider.endAllCalls, [true])
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(activeIds.isEmpty)
        XCTAssertNil(coordinator.currentSessionKey)
    }

    func testSystemActivitiesDisabledEndsTrackedActivity() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.activitiesEnabled = false
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingQuestion),
            hidesTitleOnLockScreen: false
        )
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(activeIds.isEmpty)
        XCTAssertEqual(provider.ends.last?.immediate, true)
    }

    func testReconcileDropsSystemDismissedActivity() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.simulateSystemDismissAll()

        await coordinator.reconcileSystemState()
        XCTAssertNil(coordinator.currentSessionKey)

        // The same activation must not be resurrected after the user dismissed it.
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 1)
    }

    func testDismissedActivationStaysDismissedAfterFocusingAnotherSession() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.simulateSystemDismissAll()
        await coordinator.reconcileSystemState()
        XCTAssertNil(coordinator.currentSessionKey)

        // Focus a different running session; its card starts normally.
        let other = running(
            routeKey: "22222222222222222222222222222222",
            sessionId: "session-2",
            startedAtUnixMs: 1_700_000_001_000
        )
        await coordinator.apply(projection: other, hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 2)

        // Returning to the activation the user swiped away must not resurrect
        // its card: the dismissal belongs to that activation, not to the
        // most recently started activity.
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertEqual(
            provider.startRequests.count,
            2,
            "a user-dismissed activation must stay dismissed"
        )
        XCTAssertNil(
            coordinator.currentSessionKey,
            "focusing the dismissed session still ends the previous focus"
        )
    }

    func testIdentityResetEndsAllActivitiesAndClearsState() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.clearForIdentityReset()

        XCTAssertEqual(provider.endAllCalls, [true])
        XCTAssertNil(coordinator.currentSessionKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(activeIds.isEmpty)
    }

    func testClearedProjectionEndsTrackedActivityImmediately() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: false)

        let end = try XCTUnwrap(provider.ends.last)
        XCTAssertTrue(
            end.immediate,
            "clearing projection must not leave a running card in a 5-minute dismissal window"
        )
        XCTAssertNil(coordinator.currentSessionKey)
    }

    func testStartedResultWithoutIdentifierIsNotTracked() async {
        provider.exposesStartedIdentifier = false
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertNil(coordinator.currentSessionKey)
    }

    // MARK: - Remote updates: push tokens (Phase 3)

    func testPushToStartTokenIsForwarded() async {
        coordinator.startPushTokenObservation()
        XCTAssertEqual(provider.pushToStartObservationCount, 1)

        provider.emitPushToStartToken(Data([0xde, 0xad]))
        await drainMainActor()

        XCTAssertEqual(pushToStart, ["dead"])
    }

    func testFirstPushTokenIsForwardedWithItsIdentity() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.pushTokenObservationIds, ["activity-1"])

        provider.emitPushToken(activityId: "activity-1", token: Data([0xab, 0xcd, 0x01]))
        await drainMainActor()

        let token = try XCTUnwrap(forwarded.last)
        XCTAssertEqual(token.tokenHex, "abcd01")
        XCTAssertEqual(token.hostId, "host-1")
        XCTAssertEqual(token.sessionId, "session-1")
        XCTAssertEqual(token.routeKey, "0123456789abcdef0123456789abcdef")
        XCTAssertEqual(token.startedAtUnixMs, 1_700_000_000_000)
    }

    func testTokenRotationForwardsEveryNewToken() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)

        provider.emitPushToken(activityId: "activity-1", token: Data([0xaa, 0x01]))
        await drainMainActor()
        provider.emitPushToken(activityId: "activity-1", token: Data([0xbb, 0x02]))
        await drainMainActor()

        XCTAssertEqual(forwarded.map(\.tokenHex), ["aa01", "bb02"])
        XCTAssertEqual(
            provider.pushTokenObservationIds,
            ["activity-1"],
            "one observation per activity; a rotated token replaces the binding"
        )
    }

    func testTerminalEndCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .completed),
            hidesTitleOnLockScreen: false
        )
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "", "a terminal end unbinds the Cloud row")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])

        // The observation is gone: a late token must not resurrect the binding.
        let forwardedCount = forwarded.count
        provider.emitPushToken(activityId: "activity-1", token: Data([0x02]))
        await drainMainActor()
        XCTAssertEqual(forwarded.count, forwardedCount)
    }

    func testSessionSwitchCancelsPreviousObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        let second = running(
            routeKey: "22222222222222222222222222222222",
            sessionId: "session-2",
            startedAtUnixMs: 1_700_000_001_000
        )
        await coordinator.apply(projection: second, hidesTitleOnLockScreen: false)
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "", "the switched-away session unbinds")
        XCTAssertEqual(forwarded.last?.routeKey, "0123456789abcdef0123456789abcdef")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
        XCTAssertEqual(provider.pushTokenObservationIds, ["activity-1", "activity-2"])
    }

    func testPrivacyChangeCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: true)
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
    }

    func testDisableCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        preferences.liveActivitiesEnabled = false
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        await drainMainActor()

        XCTAssertEqual(provider.endAllCalls, [true])
        XCTAssertEqual(forwarded.last?.tokenHex, "")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
    }

    func testIdentityResetCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        await coordinator.clearForIdentityReset()
        await drainMainActor()

        XCTAssertEqual(provider.endAllCalls, [true])
        XCTAssertEqual(forwarded.last?.tokenHex, "")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
    }

    func testIdentityResetCanSuppressUnbindWhenCallerClearedRegistration() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()
        let countBeforeReset = forwarded.count

        await coordinator.clearForIdentityReset(notifyUnbound: false)
        await drainMainActor()

        XCTAssertEqual(provider.endAllCalls, [true])
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
        XCTAssertEqual(forwarded.count, countBeforeReset)
    }

    func testReconcileSystemDismissalCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()
        provider.simulateSystemDismissAll()

        await coordinator.reconcileSystemState()
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "", "a system swipe-away unbinds the Cloud row")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])

        let forwardedCount = forwarded.count
        provider.emitPushToken(activityId: "activity-1", token: Data([0x02]))
        await drainMainActor()
        XCTAssertEqual(forwarded.count, forwardedCount)
    }

    func testClearedProjectionCancelsObservationAndUnbinds() async {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        provider.emitPushToken(activityId: "activity-1", token: Data([0x01]))
        await drainMainActor()

        await coordinator.apply(projection: nil, hidesTitleOnLockScreen: false)
        await drainMainActor()

        XCTAssertEqual(forwarded.last?.tokenHex, "")
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
    }

    // MARK: - Remote updates: stale policy (Phase 3)

    func testRemoteModeUsesOneHourStaleDeadline() async throws {
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        let request = try XCTUnwrap(provider.startRequests.first)
        XCTAssertTrue(request.remotePushEligible, "the provider must attempt pushType .token")
        XCTAssertEqual(
            request.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow)
        )

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(
            provider.updates.first?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow)
        )

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .completed),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(
            provider.ends.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow)
        )
    }

    func testLocalModeUsesFiveMinuteStaleDeadline() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        let request = try XCTUnwrap(provider.startRequests.first)
        XCTAssertFalse(request.remotePushEligible)
        XCTAssertEqual(
            request.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingQuestion, pendingCount: 1),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(
            provider.updates.first?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .failed),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(
            provider.ends.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )
    }

    func testTokenRequestFallbackKeepsLocalStalePolicy() async throws {
        // Eligible for remote updates but the OS rejected the `.token` request:
        // the activity still starts, and the stale policy stays local-only.
        provider.remoteUpdatesActiveOnStart = false
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        let request = try XCTUnwrap(provider.startRequests.first)
        XCTAssertTrue(request.remotePushEligible)
        XCTAssertNotNil(coordinator.currentSessionKey, "the activity must not be lost")
        // The fallback rewrites the initial remote deadline to the local window.
        XCTAssertEqual(
            provider.updates.first?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "a tokenless fallback must not restart-loop while eligibility stays true"
        )
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )
    }

    func testLocalActivityUpgradesToRemoteOncePushRegistrationIsReady() async throws {
        // Cold start: the activity is requested before Cloud push is confirmed,
        // so it starts tokenless with the five-minute local stale policy.
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: false
        )
        XCTAssertEqual(provider.startRequests.count, 1)
        XCTAssertFalse(provider.startRequests[0].remotePushEligible)
        XCTAssertEqual(
            provider.startRequests[0].staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow)
        )

        // The registration confirms while the same activation is still open.
        // The tokenless activity cannot receive remote updates, so it must be
        // replaced by a `.token` activity instead of staying local-only.
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertEqual(provider.startRequests.count, 2)
        XCTAssertTrue(provider.startRequests[1].remotePushEligible)
        XCTAssertEqual(
            provider.startRequests[1].staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow)
        )
        XCTAssertEqual(provider.ends.map(\.id), ["activity-1"])
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
        XCTAssertEqual(provider.cancelledPushTokenObservationIds, ["activity-1"])
        XCTAssertEqual(coordinator.currentSessionKey, running().routeKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds, ["activity-2"])
    }

    func testRemoteUpgradeIsDeferredWhileBackgrounded() async {
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: false
        )
        await coordinator.sceneDidLeaveForeground()

        // Eligibility changes while the app is in the background: ending the
        // card now would lose it, because a scene cannot request a replacement.
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(provider.startRequests.count, 1)
        XCTAssertTrue(provider.ends.isEmpty, "the local card must survive until foreground")

        await coordinator.sceneDidBecomeActive()
        XCTAssertEqual(provider.startRequests.count, 2)
        XCTAssertTrue(provider.startRequests.last?.remotePushEligible ?? false)
        XCTAssertEqual(provider.ends.map(\.id), ["activity-1"])
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds, ["activity-2"])
    }

    func testProviderReportedRemoteModeDrivesStalePolicy() async throws {
        // The start result, not the request, is authoritative for the policy.
        provider.remoteUpdatesActiveOnStart = true
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false
        )
        XCTAssertEqual(
            provider.updates.first?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow)
        )
    }

    func testStaleOrFutureStartedAtClampsToClock() async throws {
        let nineHoursEarlierMs: Int64 = (1_700_000_000 - 9 * 3600) * 1000
        await coordinator.apply(
            projection: running(startedAtUnixMs: nineHoursEarlierMs),
            hidesTitleOnLockScreen: false
        )
        let firstRequest = try XCTUnwrap(provider.startRequests.first)
        XCTAssertEqual(firstRequest.startedAt, Date(timeIntervalSince1970: 1_700_000_000))

        let futureMs: Int64 = (1_700_000_000 + 600) * 1000
        await coordinator.apply(
            projection: running(
                routeKey: "33333333333333333333333333333333",
                sessionId: "session-future",
                startedAtUnixMs: futureMs
            ),
            hidesTitleOnLockScreen: false
        )
        let secondRequest = try XCTUnwrap(provider.startRequests.last)
        XCTAssertEqual(secondRequest.startedAt, Date(timeIntervalSince1970: 1_700_000_000))
    }

    // MARK: - Overlapping entry points

    func testForegroundReplayDuringStartDoesNotRequestSecondActivity() async throws {
        provider.startGateEnabled = true
        let first = Task {
            await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        }
        await provider.waitForStart()

        // The scene becomes active again while Activity.request is suspended.
        // A second request for the same focus would leave two cards behind and
        // orphan the first one outside `tracked`.
        let replay = Task { await coordinator.sceneDidBecomeActive() }
        await waitUntil { provider.startRequests.count >= 2 }
        provider.startGateEnabled = false
        provider.releaseStart()
        await first.value
        await replay.value

        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "an overlapping foreground replay must not request a second activity"
        )
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds, ["activity-1"])
        XCTAssertEqual(coordinator.currentSessionKey, running().routeKey)
    }

    func testIdentityResetDuringInFlightStartLeavesNoActivityOrFocus() async throws {
        provider.startGateEnabled = true
        let apply = Task {
            await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        }
        await provider.waitForStart()

        // Sign-out / instance switch lands while Activity.request is in flight.
        // The requested activity belongs to the previous identity and must not
        // become tracked after the reset already ended everything.
        let reset = Task { await coordinator.clearForIdentityReset() }
        await waitUntil { provider.endAllCalls.count >= 1 }
        provider.startGateEnabled = false
        provider.releaseStart()
        await apply.value
        await reset.value

        XCTAssertNil(coordinator.currentSessionKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(
            activeIds.isEmpty,
            "an activity requested before the identity reset must not survive it"
        )
        XCTAssertEqual(provider.endAllCalls, [true])
    }

    func testDisableDuringInFlightStartLeavesNoActivityOrFocus() async throws {
        provider.startGateEnabled = true
        let apply = Task {
            await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        }
        await provider.waitForStart()

        let disable = Task { await coordinator.disable() }
        await waitUntil { provider.endAllCalls.count >= 1 }
        provider.startGateEnabled = false
        provider.releaseStart()
        await apply.value
        await disable.value

        XCTAssertNil(coordinator.currentSessionKey)
        let activeIds = await provider.activeActivityIds()
        XCTAssertTrue(
            activeIds.isEmpty,
            "an activity requested while the user was disabling Live Activities must end too"
        )
        XCTAssertEqual(provider.endAllCalls, [true])
        XCTAssertTrue(provider.ends.isEmpty)
    }

    func testReconcileDoesNotForgetFocusStartedDuringStaleDismissalCheck() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        let second = running(
            routeKey: "22222222222222222222222222222222",
            sessionId: "session-2",
            startedAtUnixMs: 1_700_000_001_000
        )

        // A was already dismissed in the system UI; the pending inventory check
        // still reports the pre-dismissal state at call time.
        provider.simulateSystemDismissAll()
        provider.activeIdsGateEnabled = true
        let reconcile = Task { await coordinator.reconcileSystemState() }
        await provider.waitForActiveIdsQuery()

        // Focus switches to session B while A's stale inventory check is pending.
        // When it answers, A is missing from the old snapshot; the check must not
        // clear the newly tracked B along with it.
        let switchToB = Task {
            await coordinator.apply(projection: second, hidesTitleOnLockScreen: false)
        }
        await waitUntil { provider.startRequests.count >= 2 }
        provider.activeIdsGateEnabled = false
        provider.releaseActiveIds()
        await reconcile.value
        await switchToB.value

        XCTAssertEqual(
            coordinator.currentSessionKey,
            second.routeKey,
            "a stale system-dismissal check must not clear the focus that started while it was pending"
        )
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds, ["activity-2"])

        // Replaying B's projection must not start a duplicate card for a focus
        // the reconciliation wrongly forgot.
        await coordinator.apply(projection: second, hidesTitleOnLockScreen: false)
        XCTAssertEqual(
            provider.startRequests.count,
            2,
            "the surviving focus must not be requested a second time"
        )
        let activeAfterReplay = await provider.activeActivityIds()
        XCTAssertEqual(activeAfterReplay, ["activity-2"])
    }

    // MARK: - Metadata

    func testProjectionMetadataIsMirrored() async throws {
        await coordinator.apply(projection: running(), hidesTitleOnLockScreen: false)
        let stored = try XCTUnwrap(
            try metadataStore.entry(for: "0123456789abcdef0123456789abcdef")
        )
        XCTAssertEqual(stored.title, "Fix the failing build")
        XCTAssertEqual(stored.workspaceLabel, "whalerein")
        XCTAssertEqual(stored.hostLabel, "MacBook")
        XCTAssertEqual(stored.agentLabel, "DSH")
    }

    // MARK: - Redaction

    func testCapturedLogsNeverContainTitlesOrTokenLikeValues() async throws {
        let secretTitle = "TOP-SECRET-SESSION-TITLE"
        let token = "tok_live_abcdef1234567890"
        await coordinator.apply(
            projection: running(title: secretTitle, agentLabel: token),
            hidesTitleOnLockScreen: false
        )
        // A real activity push token must never be logged either; only its byte
        // length and the truncated route key are allowed.
        provider.emitPushToken(activityId: "activity-1", token: Data([0xfe, 0xed, 0xfa, 0xce]))
        await drainMainActor()
        await coordinator.apply(
            projection: NotificationTestSupport.projection(
                phase: .completed,
                title: secretTitle,
                agentLabel: token
            ),
            hidesTitleOnLockScreen: false
        )
        await coordinator.reconcileSystemState()

        let text = try NotificationTestSupport.capturedLogText(log)
        XCTAssertFalse(text.isEmpty)
        XCTAssertFalse(text.contains(secretTitle))
        XCTAssertFalse(text.contains(token))
        XCTAssertFalse(text.contains("feedface"))
        XCTAssertFalse(text.contains("0123456789abcdef0123456789abcdef"))
    }

    func testAdoptsExistingSystemActivityAndClearsDuplicates() async {
        let proj = running()
        provider.seedSystemActivity(LiveActivityRecord(
            id: "stale-orphan",
            hostId: proj.session.hostId,
            sessionId: proj.session.sessionId,
            routeKey: proj.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 100
            )
        ))
        provider.seedSystemActivity(LiveActivityRecord(
            id: "push-to-start-card",
            hostId: proj.session.hostId,
            sessionId: proj.session.sessionId,
            routeKey: proj.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 200
            ),
            hasPushToken: true
        ))

        await coordinator.apply(
            projection: proj,
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertTrue(
            provider.startRequests.isEmpty,
            "must adopt the existing OS card instead of starting a duplicate"
        )
        XCTAssertEqual(provider.ends.map(\.id), ["stale-orphan"])
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
        let activeIds = await provider.activeActivityIds()
        XCTAssertEqual(activeIds, ["push-to-start-card"])
    }

    func testTerminalProjectionEndsAdoptedSystemActivityWithoutStartingNewCard() async {
        let completed = NotificationTestSupport.projection(phase: .completed)
        provider.seedSystemActivity(LiveActivityRecord(
            id: "surviving-card",
            hostId: completed.session.hostId,
            sessionId: completed.session.sessionId,
            routeKey: completed.routeKey,
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 100
            )
        ))

        await coordinator.apply(projection: completed, hidesTitleOnLockScreen: false)

        XCTAssertTrue(provider.startRequests.isEmpty)
        XCTAssertEqual(provider.ends.map(\.id), ["surviving-card"])
        XCTAssertEqual(provider.ends.first?.state?.phase, .completed)
    }

    func testTerminalElapsedFormatterFreezesCompletedAndFailedDurations() {
        let start = Date(timeIntervalSince1970: 1_000)
        XCTAssertNil(
            SessionActivityElapsedFormatter.frozenText(
                phase: .running,
                startedAt: start,
                updatedAtUnixSeconds: 1_062
            )
        )
        XCTAssertEqual(
            SessionActivityElapsedFormatter.frozenText(
                phase: .completed,
                startedAt: start,
                updatedAtUnixSeconds: 1_062
            ),
            "1:02"
        )
        XCTAssertEqual(
            SessionActivityElapsedFormatter.frozenText(
                phase: .failed,
                startedAt: start,
                updatedAtUnixSeconds: 1_000 + 3_665
            ),
            "1:01:05"
        )
    }

    func testForegroundSwipeAwayDoesNotBlockNextSessionOrNewActivation() async {
        await coordinator.apply(projection: running(sessionId: "s1", startedAtUnixMs: 1_000), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 1)

        // User swipes away the card while app stays in foreground.
        provider.simulateSystemDismissAll()

        // Same activation must stay dismissed.
        await coordinator.apply(projection: running(sessionId: "s1", startedAtUnixMs: 1_000), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 1)

        // Switching to a different running session starts immediately without needing a second projection.
        await coordinator.apply(projection: running(sessionId: "s2", startedAtUnixMs: 2_000), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 2)
        XCTAssertEqual(provider.startRequests.last?.sessionId, "s2")
    }

    func testNewActivationForSameSessionReplacesOldCardWithFreshStartTime() async {
        await coordinator.apply(projection: running(sessionId: "s1", startedAtUnixMs: 1_000), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.startRequests.count, 1)

        // Reconnect skipped the previous turn's terminal phase and landed on a fresh turn.
        await coordinator.apply(projection: running(sessionId: "s1", startedAtUnixMs: 5_000), hidesTitleOnLockScreen: false)
        XCTAssertEqual(provider.ends.map(\.id), ["activity-1"])
        XCTAssertEqual(provider.ends.first?.dismissal, .immediate)
        XCTAssertEqual(provider.startRequests.count, 2)
    }

    func testBug77_adoptedTokenlessActivityUsesLocalStaleWindowAndUpgradesInForeground() async {
        let existing = LiveActivityRecord(
            id: "adopted-local-1",
            hostId: "host-1",
            sessionId: "session-1",
            routeKey: "0123456789abcdef0123456789abcdef",
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 1_700_000_000
            )
        )
        provider.seedSystemActivity(existing)

        // While backgrounded, adopting a tokenless activity must NOT misclassify
        // it as `.remoteActive` (3600s stale deadline); it must use localStaleWindow (300s).
        await coordinator.sceneDidLeaveForeground()
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow),
            "adopted tokenless activity must use the 300s local stale window, not 3600s remote window"
        )
        XCTAssertEqual(provider.startRequests.count, 0, "cannot upgrade while backgrounded")

        // On foreground return with remotePushEligible, the coordinator must
        // upgrade the tokenless adopted activity to a `.token` activity.
        await coordinator.sceneDidBecomeActive()
        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "foreground return must upgrade a tokenless adopted activity when remote push is eligible"
        )
        XCTAssertEqual(provider.startRequests.first?.remotePushEligible, true)
    }

    func testBug77_adoptedTokenedActivityStaysRemoteActiveWithoutRestart() async {
        let existing = LiveActivityRecord(
            id: "adopted-remote-1",
            hostId: "host-1",
            sessionId: "session-1",
            routeKey: "0123456789abcdef0123456789abcdef",
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 1_700_000_000
            ),
            hasPushToken: true
        )
        provider.seedSystemActivity(existing)

        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(provider.startRequests.count, 0, "tokened adopted activity must stay adopted without restart")
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow),
            "tokened adopted activity must keep the 3600s remote stale window"
        )
    }

    func testBug77_coldRelaunchAdoptsPendingTokenActivityWithoutChurn() async {
        provider.deliversPushTokenImmediatelyOnStart = false

        // Coordinator #1 creates a `.token` activity whose initial APNs push
        // token has not arrived yet (`hasPushToken == false`).
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(provider.startRequests.count, 1)
        XCTAssertTrue(provider.ends.isEmpty)
        let activitiesBeforeRelaunch = await provider.currentActivities()
        XCTAssertEqual(activitiesBeforeRelaunch.map(\.id), ["activity-1"])
        XCTAssertEqual(activitiesBeforeRelaunch.first?.hasPushToken, false)

        // Simulate cold relaunch: recreate coordinator #2 sharing the same
        // persisted store and FakeLiveActivityProvider while `hasPushToken` is
        // still false.
        let relaunchedCoordinator = makeCoordinator()
        await relaunchedCoordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "cold relaunch must recognize a pending `.token` activity as `.remoteActive` without recreating it"
        )
        XCTAssertEqual(
            provider.ends.count,
            0,
            "cold relaunch must not end a pending `.token` activity for a redundant remote_upgrade"
        )
        XCTAssertEqual(
            provider.updates.count,
            1,
            "cold relaunch must update the adopted pending `.token` activity in place"
        )
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow),
            "adopted pending `.token` activity must keep the 3600s remote stale window"
        )
    }

    func testBug77_coldRelaunchUpgradesPersistedLocalOnlyActivityWhenRemoteBecomesEligible() async {
        // Coordinator #1 starts a `.localOnly` activity (persisted as `.localOnly`).
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: false
        )
        XCTAssertEqual(pushModeStore.mode(for: "activity-1"), .localOnly)

        // Simulate cold relaunch when remote push is now eligible on foreground:
        // the persisted `.localOnly` activity MUST still upgrade to `.token`.
        let relaunchedCoordinator = makeCoordinator()
        await relaunchedCoordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertEqual(provider.ends.map(\.id), ["activity-1"])
        XCTAssertEqual(provider.startRequests.count, 2)
        XCTAssertEqual(provider.startRequests.last?.remotePushEligible, true)
        XCTAssertNil(pushModeStore.mode(for: "activity-1"), "ended activity ID must be pruned")
        XCTAssertEqual(pushModeStore.mode(for: "activity-2"), .remoteActive)
    }

    func testBug77_pushModeStorePrunesEndedReconciledAndResetActivities() async {
        pushModeStore.set(.remoteActive, for: "stale-ghost-activity")

        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertNil(
            pushModeStore.mode(for: "stale-ghost-activity"),
            "absent activity IDs must be pruned during reconciliation"
        )
        XCTAssertEqual(pushModeStore.mode(for: "activity-1"), .remoteActive)

        // System dismissal + reconcile prunes the dismissed ID.
        provider.simulateSystemDismissAll()
        await coordinator.reconcileSystemState()
        XCTAssertNil(pushModeStore.mode(for: "activity-1"))

        // Identity reset clears all persisted push modes.
        await coordinator.apply(
            projection: running(startedAtUnixMs: 1_700_000_002_000),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(pushModeStore.mode(for: "activity-2"), .remoteActive)
        await coordinator.clearForIdentityReset()
        XCTAssertNil(pushModeStore.mode(for: "activity-2"))
    }

    func testFinalRev_pushTokenArrivalUpdatesInMemoryPushModeToRemoteActive() async {
        let existing = LiveActivityRecord(
            id: "adopted-late-token",
            hostId: "host-1",
            sessionId: "session-1",
            routeKey: "0123456789abcdef0123456789abcdef",
            hidesTitleOnLockScreen: false,
            isActive: true,
            contentState: SessionActivityContentState(
                phase: .running,
                pendingCount: 0,
                updatedAt: 1_700_000_000
            )
        )
        provider.seedSystemActivity(existing)

        // Adopt while backgrounded: initially classified as `.localOnly`.
        await coordinator.sceneDidLeaveForeground()
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(pushModeStore.mode(for: "adopted-late-token"), .localOnly)

        // Push token arrives asynchronously before foreground return.
        provider.emitPushToken(activityId: "adopted-late-token", token: Data([0xaa, 0xbb, 0xcc, 0xdd]))
        await drainMainActor()
        XCTAssertEqual(pushModeStore.mode(for: "adopted-late-token"), .remoteActive)

        // Return to foreground and apply a state change: must NOT trigger a
        // spurious `remote_upgrade` restart, and must use remoteStaleWindow (3600s).
        await coordinator.sceneDidBecomeActive()
        await coordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertTrue(
            provider.startRequests.isEmpty,
            "activity that already received a push token must not trigger a spurious remote_upgrade"
        )
        XCTAssertTrue(
            provider.ends.isEmpty,
            "activity that already received a push token must not be ended on foreground return"
        )
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.remoteStaleWindow),
            "activity that received a push token must switch in-memory stale window to remoteStaleWindow (3600s)"
        )
    }

    func testFinalRev_coldRelaunchPreservesPersistedRemoteRequestedWithoutRestartLoop() async {
        // Coordinator #1 requests a `.token` activity, but the OS falls back to
        // tokenless (`.remoteRequested`).
        provider.remoteUpdatesActiveOnStart = false
        await coordinator.apply(
            projection: running(),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )
        XCTAssertEqual(provider.startRequests.count, 1)
        XCTAssertEqual(pushModeStore.mode(for: "activity-1"), .remoteRequested)

        // Simulate cold relaunch in foreground: adoption must preserve
        // `.remoteRequested` rather than collapsing to `.localOnly` and
        // triggering a restart loop.
        let relaunchedCoordinator = makeCoordinator()
        await relaunchedCoordinator.apply(
            projection: NotificationTestSupport.projection(phase: .awaitingApproval, pendingCount: 1),
            hidesTitleOnLockScreen: false,
            remotePushEligible: true
        )

        XCTAssertEqual(
            provider.startRequests.count,
            1,
            "cold relaunch must preserve persisted .remoteRequested without triggering a remote_upgrade restart loop"
        )
        XCTAssertTrue(
            provider.ends.isEmpty,
            "cold relaunch must not end a persisted .remoteRequested activity"
        )
        XCTAssertEqual(
            pushModeStore.mode(for: "activity-1"),
            .remoteRequested,
            "persisted .remoteRequested must not be overwritten with .localOnly on adoption"
        )
        XCTAssertEqual(
            provider.updates.last?.staleDate,
            fixedNow.addingTimeInterval(SessionLiveActivityCoordinator.localStaleWindow),
            "adopted .remoteRequested activity must keep the 300s local stale window"
        )
    }

    private func waitUntil(
        attempts: Int = 100,
        _ condition: @MainActor () -> Bool
    ) async {
        for _ in 0..<attempts {
            if condition() { return }
            await Task.yield()
            try? await Task.sleep(for: .milliseconds(10))
        }
    }
}
