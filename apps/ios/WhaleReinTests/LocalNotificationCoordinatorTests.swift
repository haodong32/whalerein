// Local notification coordinator: switch gating, foreground suppression,
// replay dedupe, badge transitions, metadata mirroring and log redaction.

import Foundation
import UserNotifications
import WhaleReinMobile
import XCTest
@testable import WhaleRein

@MainActor
final class LocalNotificationCoordinatorTests: XCTestCase {
    private var directory: URL!
    private var center: SpyNotificationCenter!
    private var preferences: NotificationPreferencesStore!
    private var metadataStore: NotificationMetadataStore!
    private var log: AppLog!
    private var coordinator: LocalNotificationCoordinator!
    private var suiteName: String!

    override func setUpWithError() throws {
        directory = try NotificationTestSupport.makeDirectory()
        (preferences, _, suiteName) = NotificationTestSupport.makePreferences()
        center = SpyNotificationCenter()
        metadataStore = NotificationTestSupport.makeMetadataStore(in: directory)
        log = NotificationTestSupport.makeLog(in: directory)
        coordinator = makeCoordinator()
    }

    override func tearDownWithError() throws {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        try? FileManager.default.removeItem(at: directory)
        directory = nil
        center = nil
        preferences = nil
        metadataStore = nil
        log = nil
        coordinator = nil
        suiteName = nil
    }

    private func makeCoordinator() -> LocalNotificationCoordinator {
        LocalNotificationCoordinator(dependencies: LocalNotificationCoordinator.Dependencies(
            center: center,
            preferences: preferences,
            metadataStore: metadataStore,
            log: log
        ))
    }

    private var lastBadge: Int? { center.badges.last }

    // MARK: - Gating

    func testMasterSwitchOffPostsNothingAndCancelsPending() async throws {
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval)
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(center.addedRequests.count, 1)

        preferences.alertsEnabled = false
        let next = NotificationTestSupport.alert(eventId: "event-2", phase: .completed)
        await coordinator.consume(alerts: [next], openRouteKey: nil, appIsActive: false)

        XCTAssertEqual(center.addedRequests.count, 1, "master off must post nothing")
        XCTAssertFalse(center.removedPendingIdentifiers.isEmpty)
        XCTAssertFalse(center.removedDeliveredIdentifiers.isEmpty)
        XCTAssertEqual(lastBadge, 0)
    }

    func testChildSwitchesGateAttentionAndCompletion() async {
        preferences.approvalsEnabled = false
        preferences.completionEnabled = false

        let approval = NotificationTestSupport.alert(eventId: "e1", phase: .awaitingApproval)
        let question = NotificationTestSupport.alert(eventId: "e2", phase: .awaitingQuestion)
        let completed = NotificationTestSupport.alert(eventId: "e3", phase: .completed)
        let failed = NotificationTestSupport.alert(eventId: "e4", phase: .failed)
        await coordinator.consume(
            alerts: [approval, question, completed, failed],
            openRouteKey: nil,
            appIsActive: false
        )
        XCTAssertTrue(center.addedRequests.isEmpty)

        preferences.approvalsEnabled = true
        let nextApproval = NotificationTestSupport.alert(eventId: "e5", phase: .awaitingApproval)
        await coordinator.consume(alerts: [nextApproval], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(center.addedRequests.count, 1)

        preferences.completionEnabled = true
        let nextCompleted = NotificationTestSupport.alert(eventId: "e6", phase: .completed)
        await coordinator.consume(alerts: [nextCompleted], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(center.addedRequests.count, 2)
    }

    // MARK: - Foreground suppression

    func testActiveSameSessionIsSuppressedSilently() async {
        let routeKey = "0123456789abcdef0123456789abcdef"
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval, routeKey: routeKey)
        await coordinator.consume(
            alerts: [alert],
            openRouteKey: routeKey,
            appIsActive: true
        )
        XCTAssertTrue(center.addedRequests.isEmpty)
        XCTAssertEqual(lastBadge, 0)
    }

    func testActiveOtherSessionStillPostsBanner() async {
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval)
        await coordinator.consume(
            alerts: [alert],
            openRouteKey: "another-route-key-0000000000000000",
            appIsActive: true
        )
        XCTAssertEqual(center.addedRequests.count, 1)
    }

    // MARK: - Content & privacy

    func testContentCarriesGenericBodyAndRoutingMetadata() async throws {
        let alert = NotificationTestSupport.alert(
            phase: .completed,
            title: "SECRET-SESSION-TITLE",
            agentLabel: "DSH"
        )
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)

        let request = try XCTUnwrap(center.addedRequests.first)
        XCTAssertEqual(request.identifier, alert.eventId)
        XCTAssertEqual(request.content.title, "SECRET-SESSION-TITLE")
        XCTAssertEqual(request.content.body, L10n.notificationsCompletedBody.string)
        XCTAssertFalse(request.content.body.contains("SECRET-SESSION-TITLE"))
        XCTAssertEqual(request.content.threadIdentifier, alert.routeKey)
        XCTAssertEqual(request.content.userInfo[NotificationRoute.routeKeyKey] as? String, alert.routeKey)
        XCTAssertEqual(
            request.content.userInfo[NotificationRoute.hostIdKey] as? String,
            alert.session.hostId
        )
        XCTAssertEqual(
            request.content.userInfo[NotificationRoute.sessionIdKey] as? String,
            alert.session.sessionId
        )
        XCTAssertEqual(
            request.content.userInfo[NotificationRoute.phaseKey] as? String,
            SessionActivityPhaseValue.completed.rawValue
        )
        XCTAssertEqual(request.content.interruptionLevel, .active)
    }

    func testAttentionPhasesUseTimeSensitiveInterruption() async throws {
        let approval = NotificationTestSupport.alert(eventId: "a", phase: .awaitingApproval)
        let question = NotificationTestSupport.alert(eventId: "q", phase: .awaitingQuestion)
        await coordinator.consume(alerts: [approval, question], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(center.addedRequests.count, 2)
        XCTAssertTrue(center.addedRequests.allSatisfy { $0.content.interruptionLevel == .timeSensitive })
        XCTAssertEqual(
            center.addedRequests.first?.content.userInfo[NotificationRoute.phaseKey] as? String,
            SessionActivityPhaseValue.awaitingApproval.rawValue
        )
        XCTAssertEqual(
            center.addedRequests.last?.content.userInfo[NotificationRoute.phaseKey] as? String,
            SessionActivityPhaseValue.awaitingQuestion.rawValue
        )
    }

    func testNotificationRouteParsesPhaseFromDirectKeyAndPushPayload() {
        let direct = NotificationRoute(userInfo: [
            NotificationRoute.routeKeyKey: "0123456789abcdef0123456789abcdef",
            NotificationRoute.hostIdKey: "host-1",
            NotificationRoute.sessionIdKey: "sess-1",
            NotificationRoute.phaseKey: "awaiting_approval",
        ])
        XCTAssertEqual(direct?.phase, "awaiting_approval")

        let nested = NotificationRoute(userInfo: [
            NotificationRoute.routeKeyKey: "0123456789abcdef0123456789abcdef",
            NotificationRoute.hostIdKey: "host-1",
            NotificationRoute.sessionIdKey: "sess-1",
            WhalereinPushPayload.dictionaryKey: [
                "v": WhalereinPushPayload.supportedVersion,
                "route_key": "0123456789abcdef0123456789abcdef",
                "event_id": "fedcba9876543210fedcba9876543210",
                "phase": "awaiting_question",
            ],
        ])
        XCTAssertEqual(nested?.phase, "awaiting_question")
    }

    func testPendingInputSlotMatchingIndexSelectsExpectedApprovalOrQuestion() {
        let approvalA = ApprovalItem(
            approvalId: "appr-a",
            sessionId: "sess-1",
            toolName: "shell",
            callId: "call-a",
            reason: "Run A",
            version: 1,
            expiresAtUnixMs: 0,
            state: "pending",
            decision: "",
            instanceId: "inst-1",
            reviewAction: "Run",
            reviewTarget: "echo a",
            reviewImpact: "",
            reviewAvailability: "complete",
            actionable: true
        )
        let approvalB = ApprovalItem(
            approvalId: "appr-b",
            sessionId: "sess-1",
            toolName: "shell",
            callId: "call-b",
            reason: "Run B",
            version: 1,
            expiresAtUnixMs: 0,
            state: "pending",
            decision: "",
            instanceId: "inst-1",
            reviewAction: "Run",
            reviewTarget: "echo b",
            reviewImpact: "",
            reviewAvailability: "complete",
            actionable: true
        )
        let question = AppQuestionBatchView(
            batchId: "batch-1",
            phase: "QUESTION_OPEN",
            answerable: true,
            canCancel: true,
            contentUnavailable: false,
            questions: [],
            guardToken: "guard-1"
        )
        let items: [PendingInputSlotView.Item] = [
            .approval(approvalA),
            .approval(approvalB),
            .question(question),
        ]

        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .approval(nil), in: items), 0)
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .approval("appr-b"), in: items), 1)
        XCTAssertNil(PendingInputSlotView.matchingIndex(for: .approval("missing"), in: items))
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .question(nil), in: items), 2)
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .question("batch-1"), in: items), 2)
        XCTAssertNil(PendingInputSlotView.matchingIndex(for: .question("missing"), in: items))

        let unavailableQuestion = AppQuestionBatchView(
            batchId: "batch-unavailable",
            phase: "QUESTION_OPEN",
            answerable: true,
            canCancel: false,
            contentUnavailable: true,
            questions: [],
            guardToken: "guard-unavailable"
        )
        let mixedQuestions: [PendingInputSlotView.Item] = [
            .question(unavailableQuestion),
            .question(question),
        ]
        // Unavailable question batches stay rendered in the slot, while
        // wildcard `.question(nil)` skips them to focus the first openable batch.
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .question(nil), in: mixedQuestions), 1)
        XCTAssertNil(PendingInputSlotView.matchingIndex(for: .question("batch-unavailable"), in: mixedQuestions))

        // The next-review capsule only knows the session needs the user:
        // approvals win, then the first answerable question.
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .anyPending, in: items), 0)
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .anyPending, in: [.question(question)]), 0)
        XCTAssertEqual(PendingInputSlotView.matchingIndex(for: .anyPending, in: mixedQuestions), 1)
        XCTAssertNil(PendingInputSlotView.matchingIndex(for: .anyPending, in: []))
        XCTAssertNil(
            PendingInputSlotView.matchingIndex(for: .anyPending, in: [.question(unavailableQuestion)]),
            "an unavailable batch is not actionable, so there is nothing to open"
        )
        XCTAssertEqual(
            DeepLinkRoute.liveActivityURL(hostId: "h1", sessionId: "s1", phase: .awaitingApproval),
            DeepLinkRoute(target: .session(hostId: "h1", sessionId: "s1", focus: .approval)).url
        )
        XCTAssertEqual(
            DeepLinkRoute.liveActivityURL(hostId: "h1", sessionId: "s1", phase: .completed),
            DeepLinkRoute(target: .session(hostId: "h1", sessionId: "s1", focus: nil)).url
        )
    }

    func testHidesTitleUsesGenericTitle() async throws {
        preferences.hidesTitleOnLockScreen = true
        let alert = NotificationTestSupport.alert(phase: .failed, title: "SECRET-SESSION-TITLE")
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        let request = try XCTUnwrap(center.addedRequests.first)
        XCTAssertEqual(request.content.title, L10n.notificationsGenericTitle.string)
        XCTAssertFalse(request.content.title.contains("SECRET"))
    }

    // MARK: - Dedupe

    func testReplayedSnapshotDoesNotPostTwice() async {
        let alert = NotificationTestSupport.alert(phase: .completed)
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(center.addedRequests.count, 1)
    }

    // MARK: - Badge

    func testBadgeFollowsUnviewedAttentionNotifications() async {
        let approvalA = NotificationTestSupport.alert(
            eventId: "a",
            phase: .awaitingApproval,
            routeKey: "11111111111111111111111111111111"
        )
        let questionB = NotificationTestSupport.alert(
            eventId: "b",
            phase: .awaitingQuestion,
            routeKey: "22222222222222222222222222222222"
        )
        await coordinator.consume(alerts: [approvalA, questionB], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(lastBadge, 2)

        await coordinator.removeDelivered(routeKey: approvalA.routeKey, remoteDeliveryReady: false)
        XCTAssertEqual(lastBadge, 1)
        XCTAssertEqual(center.removedDeliveredIdentifiers.last, [approvalA.eventId])

        await coordinator.removeDelivered(routeKey: questionB.routeKey, remoteDeliveryReady: false)
        XCTAssertEqual(lastBadge, 0)

        await coordinator.acknowledgeAll()
        XCTAssertEqual(lastBadge, 0)
    }

    func testCompletionDoesNotRaiseBadge() async {
        let completed = NotificationTestSupport.alert(phase: .completed)
        await coordinator.consume(alerts: [completed], openRouteKey: nil, appIsActive: false)
        XCTAssertEqual(lastBadge, 0)
    }

    func testAcknowledgeAllClearsPendingAndDeliveredIdentifiers() async {
        let alert = NotificationTestSupport.alert(phase: .awaitingQuestion)
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        await coordinator.acknowledgeAll()

        XCTAssertEqual(center.removedPendingIdentifiers.last, [alert.eventId])
        XCTAssertEqual(center.removedDeliveredIdentifiers.last, [alert.eventId])
        XCTAssertEqual(lastBadge, 0)
    }

    // MARK: - Metadata

    func testMetadataIsMirroredForEveryAlert() async throws {
        let alert = NotificationTestSupport.alert(
            phase: .awaitingApproval,
            title: "Fix the build",
            hostLabel: "MacBook",
            agentLabel: "DSH"
        )
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)

        let stored = try XCTUnwrap(try metadataStore.entry(for: alert.routeKey))
        XCTAssertEqual(stored.title, "Fix the build")
        XCTAssertEqual(stored.hostLabel, "MacBook")
        XCTAssertEqual(stored.agentLabel, "DSH")
        XCTAssertEqual(stored.hostId, alert.session.hostId)
        XCTAssertEqual(stored.sessionId, alert.session.sessionId)
    }

    // MARK: - Authorization

    func testRequestAuthorizationWhenUndetermined() async throws {
        center.status = .notDetermined
        center.authorizationResult = true
        let granted = await coordinator.requestAuthorizationIfNeeded()
        XCTAssertTrue(granted)
        XCTAssertEqual(center.authorizationRequestCount, 1)
        XCTAssertTrue(preferences.hasRequestedAuthorization)
        center.status = .authorized
    }

    func testRequestAuthorizationRespectsExistingDenialWithoutPrompting() async {
        center.status = .denied
        let granted = await coordinator.requestAuthorizationIfNeeded()
        XCTAssertFalse(granted)
        XCTAssertEqual(center.authorizationRequestCount, 0)
        XCTAssertTrue(preferences.hasRequestedAuthorization)
    }

    // MARK: - Remote delivery

    func testRemoteReadyRegistrationSuppressesTheLocalFallback() async {
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval)
        await coordinator.consume(
            alerts: [alert],
            openRouteKey: nil,
            appIsActive: false,
            remoteDeliveryReady: true
        )
        XCTAssertTrue(
            center.addedRequests.isEmpty,
            "the remote APNs copy is authoritative once Cloud push is ready"
        )
        // The metadata mirror still feeds the Notification Service Extension.
        let entry = try? metadataStore.entry(for: alert.routeKey)
        XCTAssertEqual(entry?.title, alert.title)
        XCTAssertTrue(
            center.badges.isEmpty,
            "remote-ready alert deferral must not overwrite the APNs-managed badge"
        )
    }

    func testRemoteDeliveryNotReadyKeepsTheLocalFallback() async {
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval)
        await coordinator.consume(
            alerts: [alert],
            openRouteKey: nil,
            appIsActive: false,
            remoteDeliveryReady: false
        )
        XCTAssertEqual(center.addedRequests.count, 1)
    }

    func testRemoteReadyConsumeDoesNotOverwriteAPNsBadgeAfterLocalAttentionFallback() async {
        let alert = NotificationTestSupport.alert(phase: .awaitingApproval)
        await coordinator.consume(
            alerts: [alert],
            openRouteKey: nil,
            appIsActive: false,
            remoteDeliveryReady: false
        )
        XCTAssertEqual(center.addedRequests.count, 1)
        XCTAssertEqual(center.badges.last, 1)
        let localBadgeWrites = center.badges.count

        // Registration becomes ready while the locally posted attention route
        // is still unviewed. APNs now owns the badge; a later consume must not
        // write the local-only count over it.
        await coordinator.consume(
            alerts: [],
            openRouteKey: nil,
            appIsActive: false,
            remoteDeliveryReady: true
        )
        XCTAssertEqual(
            center.badges.count,
            localBadgeWrites,
            "remote-ready consume must not overwrite the APNs-managed badge"
        )
        XCTAssertEqual(center.addedRequests.count, 1)
    }

    // MARK: - Clearing remote-delivered notifications

    func testIdentityResetClearsRemoteDeliveredNotifications() async {
        // The NSE enriched a remote copy with the routing ids.
        center.simulateRemoteDelivery(
            identifier: "remote-approval",
            userInfo: [
                NotificationRoute.routeKeyKey: "11111111111111111111111111111111",
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-1",
            ]
        )
        // A remote copy the NSE could not enrich still carries the nested
        // `whalerein` payload; it is still this app's notification.
        center.simulateRemoteDelivery(
            identifier: "remote-unenriched",
            userInfo: [
                WhalereinPushPayload.dictionaryKey: [
                    "v": 1,
                    "route_key": "22222222222222222222222222222222",
                    "event_id": "fedcba9876543210fedcba9876543210",
                    "phase": "awaiting_approval",
                ],
            ]
        )

        await coordinator.acknowledgeAll()

        XCTAssertTrue(
            center.deliveredRequests.isEmpty,
            "identity reset must remove remote APNs notifications too"
        )
    }

    func testMasterSwitchOffClearsRemoteDeliveredNotifications() async {
        center.simulateRemoteDelivery(
            identifier: "remote-approval",
            userInfo: [
                NotificationRoute.routeKeyKey: "11111111111111111111111111111111",
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-1",
            ]
        )
        preferences.alertsEnabled = false

        await coordinator.consume(alerts: [], openRouteKey: nil, appIsActive: false)

        XCTAssertTrue(
            center.deliveredRequests.isEmpty,
            "turning alerts off must clear the remote copies already in Notification Center"
        )
    }

    func testSessionOpenClearsOnlyItsRemoteDeliveredNotification() async {
        let routeA = "33333333333333333333333333333333"
        let routeB = "44444444444444444444444444444444"
        center.simulateRemoteDelivery(
            identifier: "remote-a",
            userInfo: [
                NotificationRoute.routeKeyKey: routeA,
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-a",
            ]
        )
        center.simulateRemoteDelivery(
            identifier: "remote-b",
            userInfo: [
                NotificationRoute.routeKeyKey: routeB,
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-b",
            ]
        )

        await coordinator.removeDelivered(routeKey: routeA, remoteDeliveryReady: false)

        XCTAssertEqual(
            center.deliveredRequests.map(\.identifier),
            ["remote-b"],
            "opening one session clears its remote copy without touching other sessions"
        )
        XCTAssertEqual(
            center.badges.last,
            1,
            "opening session A must preserve badge count for unread remote session B"
        )
    }

    func testRemoteReadySessionOpenDoesNotOverwriteAPNsBadge() async {
        let routeA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        let routeB = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        center.simulateRemoteDelivery(
            identifier: "remote-a",
            userInfo: [
                NotificationRoute.routeKeyKey: routeA,
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-a",
            ]
        )
        center.simulateRemoteDelivery(
            identifier: "remote-b",
            userInfo: [
                NotificationRoute.routeKeyKey: routeB,
                NotificationRoute.hostIdKey: "host-1",
                NotificationRoute.sessionIdKey: "session-b",
            ]
        )

        await coordinator.removeDelivered(routeKey: routeA, remoteDeliveryReady: true)

        XCTAssertEqual(
            center.deliveredRequests.map(\.identifier),
            ["remote-b"],
            "opening one session still removes only its own delivered copy"
        )
        XCTAssertTrue(
            center.badges.isEmpty,
            "opening a session while remote delivery is active must not overwrite the APNs-managed badge"
        )
    }

    // MARK: - Redaction

    func testCapturedLogsNeverContainTitlesOrTokenLikeValues() async throws {
        let secretTitle = "TOP-SECRET-SESSION-TITLE"
        let token = "tok_live_abcdef1234567890"
        let alert = NotificationTestSupport.alert(
            phase: .awaitingApproval,
            title: secretTitle,
            agentLabel: token
        )
        await coordinator.consume(alerts: [alert], openRouteKey: nil, appIsActive: false)
        center.status = .notDetermined
        _ = await coordinator.requestAuthorizationIfNeeded()

        let text = try NotificationTestSupport.capturedLogText(log)
        XCTAssertFalse(text.isEmpty)
        XCTAssertFalse(text.contains(secretTitle))
        XCTAssertFalse(text.contains(token))
        XCTAssertFalse(text.contains(alert.eventId))
        XCTAssertFalse(text.contains(alert.routeKey), "only the truncated prefix may appear")
    }
}
