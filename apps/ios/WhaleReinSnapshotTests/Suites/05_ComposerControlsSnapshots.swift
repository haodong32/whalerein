// Bucket `05-composer-controls` golden snapshots: composer bar and options,
// approval/question cards with the pinned pending-input slot, and the pending
// queue strip.
//
// Each test class covers one component group so `--only <ClassName>` re-runs
// seconds-fast. Views are instantiated directly from deterministic Core
// fixtures (`Fixtures_05Composer.swift`); no test drives an async app-state
// machine except the single `openConversation` dispatch that reaches the
// terminal offline availability, which is the same path a cold launch takes.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

// MARK: - Composer bar

/// Wrapper that owns the focus binding `ComposerView` requires.
private struct ComposerHost: View {
    let bridge: AppStateBridge

    @State private var focused = false

    var body: some View {
        ComposerView(
            bridge: bridge,
            hostId: bridge.openHostId,
            sessionId: bridge.openSessionId,
            focused: $focused
        )
    }
}

@MainActor
final class Composer05ViewSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 320)

    /// Project the requested running preference into Core first: the composer
    /// renders Core's `delivery.running` / `delivery.idle`, never a local rule.
    private func composer(
        _ bridge: AppStateBridge,
        delivery: AppDeliveryChoice = .queue
    ) async -> some View {
        await bridge.setDefaultRunningDelivery(delivery)
        return ComposerSnapshotFixtures.fullWidthSurface(
            ComposerHost(bridge: bridge)
        )
    }

    func test_composer_emptyInput() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotView(
            await composer(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "empty-input",
            canvas: canvas
        )
    }

    func test_composer_multilineInput() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.draftText = ComposerSnapshotFixtures.multilineDraft
        assertSnapshotView(
            await composer(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "multiline-input",
            canvas: canvas
        )
    }

    func test_composer_runningSteer() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        bridge.draftText = "Steer the running turn with this note."
        assertSnapshotView(
            await composer(bridge, delivery: .steer),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "running-steer",
            canvas: canvas
        )
    }

    func test_composer_runningQueue() async throws {
        let bridge = try AppStateBridge.scenario("conversation.running-tools")
        bridge.draftText = "Add this to the queue after the turn."
        assertSnapshotView(
            await composer(bridge, delivery: .queue),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "running-queue",
            canvas: canvas
        )
    }

    func test_composer_submittingSend() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        bridge.draftText = "Summarise the failing tests."
        bridge.sendingSessionKeys.insert(
            AppStateBridge.conversationScopeKey(
                hostId: bridge.openHostId, sessionId: bridge.openSessionId
            )
        )
        assertSnapshotView(
            await composer(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "submitting-send",
            canvas: canvas
        )
    }

    func test_composer_unavailable() async throws {
        let bridge = try await ComposerSnapshotFixtures.unavailableBridge()
        assertSnapshotView(
            await composer(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "unavailable-revoked",
            canvas: canvas
        )
    }

    func test_composer_unavailable_dark() async throws {
        let bridge = try await ComposerSnapshotFixtures.unavailableBridge()
        assertSnapshotView(
            await composer(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "unavailable-revoked",
            variant: .dark,
            canvas: canvas
        )
    }

    func test_composer_allStacked() async throws {
        let bridge = try AppStateBridge.fixture(
            ComposerSnapshotFixtures.spec(
                queue: [
                    ComposerSnapshotFixtures.queueItem(
                        id: "queue-1",
                        text: "Add a dark snapshot for the approval card"
                    ),
                    ComposerSnapshotFixtures.queueItem(
                        id: "queue-2",
                        text: "Run the snapshot verify pass twice"
                    ),
                ],
                approval: ComposerSnapshotFixtures.approval(),
                draftText: "Steer the running turn with this note.",
                running: true
            )
        )
        bridge.conversationActionError = .errorTimeout
        assertSnapshotView(
            await composer(bridge, delivery: .queue),
            bucket: .composerControls,
            kind: .component,
            component: "composer",
            state: "all-stacked",
            canvas: CGSize(width: 393, height: 560)
        )
    }
}

// MARK: - Composer options bar

@MainActor
final class Composer05OptionsBarSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 90)

    private func bar(_ bridge: AppStateBridge) -> some View {
        ComposerSnapshotFixtures.surface(
            ComposerOptionsBar(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                open: {}
            ),
            padding: 12
        )
    }

    func test_optionsBar_modelSelected() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "model-selected",
            canvas: canvas
        )
    }

    func test_optionsBar_modelSelected_dark() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "model-selected",
            variant: .dark,
            canvas: canvas
        )
    }

    func test_optionsBar_offlineDisabled() async throws {
        let bridge = try await ComposerSnapshotFixtures.unavailableBridge()
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "offline-disabled",
            canvas: canvas
        )
    }

    func test_optionsBar_loading() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.picker = nil
        mgmt.effectiveModel = nil
        mgmt.sessionModelStatus = .loading
        mgmt.modelBadgeState = .loading
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "loading",
            canvas: canvas
        )
    }

    func test_optionsBar_loadFailed() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.picker = nil
        mgmt.effectiveModel = nil
        mgmt.sessionModelStatus = .failed
        mgmt.modelBadgeState = .failed
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "load-failed",
            canvas: canvas
        )
    }

    func test_optionsBar_unselected() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.picker = nil
        mgmt.effectiveModel = nil
        mgmt.sessionModelStatus = .ready
        mgmt.modelBadgeState = .unselected
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "unselected",
            canvas: canvas
        )
    }

    func test_optionsBar_submitting() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.selection.status = .submitting
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "submitting",
            canvas: canvas
        )
    }

    func test_optionsBar_warningStale() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.picker?.stale = true
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "warning-stale",
            canvas: canvas
        )
    }

    func test_optionsBar_disambiguatedProvider() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        var mgmt = try XCTUnwrap(bridge.sessionManagement)
        mgmt.revision += 1
        mgmt.picker?.effective?.disambiguateProvider = true
        mgmt.effectiveModel?.disambiguateProvider = true
        bridge.apply(.sessionManagement(mgmt))
        assertSnapshotView(
            bar(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "composer-options-bar",
            state: "disambiguated-provider",
            canvas: canvas
        )
    }
}

// MARK: - Composer options sheet

@MainActor
final class Composer05OptionsSnapshots: XCTestCase {
    private func background(_ bridge: AppStateBridge) -> some View {
        NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                sessionTitle: "Runtime diagnostics",
                reasoningVisible: true,
                isCached: false
            )
        }
    }

    private func options(_ bridge: AppStateBridge) -> some View {
        ComposerOptionsView(
            bridge: bridge,
            hostId: bridge.openHostId,
            sessionId: bridge.openSessionId,
            source: .active
        )
    }

    func test_options_modelsAndEfforts() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        assertSnapshotSheet(
            background: background(bridge),
            sheet: options(bridge),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-options",
            state: "active-models-efforts",
        )
    }

    func test_options_modelsAndEfforts_dark() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        assertSnapshotSheet(
            background: background(bridge),
            sheet: options(bridge),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-options",
            state: "active-models-efforts",
            variant: .dark,
        )
    }

    func test_options_modelsAndEfforts_largeFont() throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        assertSnapshotSheet(
            background: background(bridge),
            sheet: options(bridge),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-options",
            state: "active-models-efforts",
            variant: .largeFont,
        )
    }

    func test_options_catalogLoading() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge()
        assertSnapshotSheet(
            background: background(bridge),
            sheet: options(bridge),
            detent: .medium,
            bucket: .composerControls,
            component: "composer-options",
            state: "catalog-loading",
        )
    }
}

// MARK: - Pinned pending-input slot

@MainActor
final class Composer05PendingInputSlotSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 170)

    private func slot(_ bridge: AppStateBridge) -> some View {
        ComposerSnapshotFixtures.surface(
            PendingInputSlotView(bridge: bridge),
            padding: 12
        )
    }

    func test_pendingSlot_singleApproval() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            approval: ComposerSnapshotFixtures.approval()
        )
        assertSnapshotView(
            slot(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-input-slot",
            state: "single-approval",
            canvas: canvas
        )
    }

    func test_pendingSlot_singleQuestion() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            question: ComposerSnapshotFixtures.singleSelectQuestionBatch()
        )
        assertSnapshotView(
            slot(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-input-slot",
            state: "single-question",
            canvas: canvas
        )
    }

    func test_pendingSlot_multiItemPager() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        assertSnapshotView(
            slot(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-input-slot",
            state: "multi-item-pager",
            canvas: canvas
        )
    }
}

// MARK: - Approval card

@MainActor
final class Composer05ApprovalCardSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 150)

    private func approvalBridge() throws -> AppStateBridge {
        try AppStateBridge.scenario("conversation.idle-ready")
    }

    private func approval(_ bridge: AppStateBridge) throws -> ApprovalItem {
        try XCTUnwrap(bridge.conversation?.approvals.first)
    }

    private func card(
        _ bridge: AppStateBridge,
        _ item: ApprovalItem,
        pager: PendingSlotPager? = nil
    ) -> some View {
        ComposerSnapshotFixtures.surface(
            ApprovalCardView(bridge: bridge, approval: item, pager: pager),
            padding: 12
        )
    }

    private let pager = PendingSlotPager(current: 1, total: 2, previous: {}, next: {})

    func test_approval_pending() throws {
        let bridge = try approvalBridge()
        let item = try approval(bridge)
        assertSnapshotView(
            card(bridge, item),
            bucket: .composerControls,
            kind: .component,
            component: "approval-card",
            state: "pending-default",
            canvas: canvas
        )
    }

    func test_approval_pendingWithPager() throws {
        let bridge = try approvalBridge()
        let item = try approval(bridge)
        assertSnapshotView(
            card(bridge, item, pager: pager),
            bucket: .composerControls,
            kind: .component,
            component: "approval-card",
            state: "pending-pager",
            canvas: canvas
        )
    }

    func test_approval_submitting() throws {
        let bridge = try approvalBridge()
        let item = try approval(bridge)
        bridge.resolvingApprovalIds.insert(item.approvalId)
        assertSnapshotView(
            card(bridge, item, pager: pager),
            bucket: .composerControls,
            kind: .component,
            component: "approval-card",
            state: "submitting",
            canvas: canvas
        )
    }

    func test_approval_pending_dark() throws {
        let bridge = try approvalBridge()
        let item = try approval(bridge)
        assertSnapshotView(
            card(bridge, item),
            bucket: .composerControls,
            kind: .component,
            component: "approval-card",
            state: "pending-default",
            variant: .dark,
            canvas: canvas
        )
    }

    /// The detail sheet presents the production sheet content over the pinned
    /// pending-input card; the action and target rows each carry a copy button.
    func test_approvalSheet_detail() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            approval: ComposerSnapshotFixtures.approval()
        )
        let item = try approval(bridge)
        assertSnapshotSheet(
            background: ComposerSnapshotFixtures.surface(
                PendingInputSlotView(bridge: bridge),
                padding: 12
            ),
            sheet: ApprovalCardView(bridge: bridge, approval: item).approvalSheet,
            detent: .large,
            bucket: .composerControls,
            component: "approval-sheet",
            state: "detail"
        )
    }

    /// No distinct target or action means no second summary line: the collapsed
    /// card stays at the pre-change height.
    func test_approval_pendingWithoutSecondaryDetail() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            approval: ComposerSnapshotFixtures.approval(reviewAction: "", reviewTarget: "")
        )
        let item = try approval(bridge)
        assertSnapshotView(
            card(bridge, item),
            bucket: .composerControls,
            kind: .component,
            component: "approval-card",
            state: "pending-no-secondary",
            canvas: canvas
        )
    }
}

// MARK: - Question card

@MainActor
final class Composer05QuestionCardSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 180)

    private func questionBridge() throws -> AppStateBridge {
        try AppStateBridge.scenario("conversation.idle-ready")
    }

    private func batch(_ bridge: AppStateBridge) throws -> AppQuestionBatchView {
        try XCTUnwrap(bridge.conversation?.questions.batches.first)
    }

    private func card(_ bridge: AppStateBridge, _ value: AppQuestionBatchView) -> some View {
        ComposerSnapshotFixtures.surface(
            QuestionCardView(bridge: bridge, batch: value),
            padding: 12
        )
    }

    func test_question_singleSelect() throws {
        let bridge = try questionBridge()
        let value = try batch(bridge)
        assertSnapshotView(
            card(bridge, value),
            bucket: .composerControls,
            kind: .component,
            component: "question-card",
            state: "single-select",
            canvas: canvas
        )
    }

    func test_question_multiSelect() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            question: ComposerSnapshotFixtures.multiSelectQuestionBatch()
        )
        let value = try batch(bridge)
        assertSnapshotView(
            card(bridge, value),
            bucket: .composerControls,
            kind: .component,
            component: "question-card",
            state: "multi-select",
            canvas: canvas
        )
    }

    func test_question_submitting() throws {
        let bridge = try questionBridge()
        let value = try batch(bridge)
        bridge.submittingQuestionBatchIds.insert(value.batchId)
        assertSnapshotView(
            card(bridge, value),
            bucket: .composerControls,
            kind: .component,
            component: "question-card",
            state: "submitting",
            canvas: canvas
        )
    }

    func test_question_multiSelect_dark() throws {
        let bridge = try ComposerSnapshotFixtures.idleBridge(
            question: ComposerSnapshotFixtures.multiSelectQuestionBatch()
        )
        let value = try batch(bridge)
        assertSnapshotView(
            card(bridge, value),
            bucket: .composerControls,
            kind: .component,
            component: "question-card",
            state: "multi-select",
            variant: .dark,
            canvas: canvas
        )
    }
}

// MARK: - Pending queue strip

@MainActor
final class Composer05PendingQueueSnapshots: XCTestCase {
    private let canvas = CGSize(width: 393, height: 140)

    private func strip(_ bridge: AppStateBridge) -> some View {
        ComposerSnapshotFixtures.surface(
            PendingQueueStrip(bridge: bridge),
            padding: 12
        )
    }

    private func queueBridge(items: [[String: Any]]) throws -> AppStateBridge {
        try ComposerSnapshotFixtures.idleBridge(queue: items)
    }

    private var singleItem: [[String: Any]] {
        [
            ComposerSnapshotFixtures.queueItem(
                id: "queue-1",
                text: "Add a dark snapshot for the approval card"
            )
        ]
    }

    private var multiItems: [[String: Any]] {
        [
            ComposerSnapshotFixtures.queueItem(
                id: "queue-1",
                text: "Add a dark snapshot for the approval card"
            ),
            ComposerSnapshotFixtures.queueItem(
                id: "queue-2",
                text: "Run the snapshot verify pass twice"
            ),
            ComposerSnapshotFixtures.queueItem(
                id: "queue-3",
                text: "Update the acceptance note"
            ),
        ]
    }

    func test_queueStrip_singleItem() throws {
        let bridge = try queueBridge(items: singleItem)
        assertSnapshotView(
            strip(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-queue-strip",
            state: "single-item",
            canvas: canvas
        )
    }

    func test_queueStrip_multiItem() throws {
        let bridge = try queueBridge(items: multiItems)
        assertSnapshotView(
            strip(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-queue-strip",
            state: "multi-item",
            canvas: canvas
        )
    }

    func test_queueStrip_singleItem_dark() throws {
        let bridge = try queueBridge(items: singleItem)
        assertSnapshotView(
            strip(bridge),
            bucket: .composerControls,
            kind: .component,
            component: "pending-queue-strip",
            state: "single-item",
            variant: .dark,
            canvas: canvas
        )
    }

    func test_queueStrip_expandedMultiItem() throws {
        let bridge = try queueBridge(items: multiItems)
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                PendingQueueStrip(bridge: bridge, initialExpanded: true),
                padding: 12
            ),
            bucket: .composerControls,
            kind: .component,
            component: "pending-queue-strip",
            state: "expanded-multi-item",
            canvas: CGSize(width: 393, height: 260)
        )
    }

    func test_queueStrip_expandedMultiItem_dark() throws {
        let bridge = try queueBridge(items: multiItems)
        assertSnapshotView(
            ComposerSnapshotFixtures.surface(
                PendingQueueStrip(bridge: bridge, initialExpanded: true),
                padding: 12
            ),
            bucket: .composerControls,
            kind: .component,
            component: "pending-queue-strip",
            state: "expanded-multi-item",
            variant: .dark,
            canvas: CGSize(width: 393, height: 260)
        )
    }

    func test_queueStrip_editSheet() throws {
        let bridge = try queueBridge(items: singleItem)
        let background = NavigationStack {
            ConversationView(
                bridge: bridge,
                hostId: bridge.openHostId,
                sessionId: bridge.openSessionId,
                sessionTitle: "Runtime diagnostics",
                reasoningVisible: true,
                isCached: false
            )
        }
        assertSnapshotSheet(
            background: background,
            sheet: QueueEditSheet(
                text: .constant("Add a dark snapshot for the approval card"),
                autoFocus: false,
                onCancel: {},
                onSave: { _ in }
            ),
            detent: .medium,
            bucket: .composerControls,
            component: "pending-queue-edit",
            state: "editing"
        )
    }
}

