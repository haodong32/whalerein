// Regressions for the transcript scroll anchor: first-layout bottom anchoring,
// idle self-sizing re-pinning, Jump-to-Bottom convergence without control
// flicker, reader intent precedence, composer inset changes, prepends, and
// session resets.

import Foundation
import SwiftUI
import Testing
import UIKit
import WhaleReinMobile
@testable import WhaleRein

// MARK: - Fake scroll host

/// Models a `UIScrollView`'s geometry without a rendered cell hierarchy, so the
/// anchor machine and the coordinator wiring can be exercised deterministically.
@MainActor
private final class FakeTranscriptScrollHost: TranscriptScrollHost {
    var viewportHeight: CGFloat = 0
    var contentHeight: CGFloat = 0
    var adjustedTopInset: CGFloat = 0
    var adjustedBottomInset: CGFloat = 0
    var contentOffsetY: CGFloat = 0
    var isUserInteracting = false
    var isDecelerating = false
    var isInsideLayoutPass = false

    private(set) var layoutCount = 0
    /// Animated row alignments plus animated offset sets: every request for a
    /// programmatic bottom animation, however it is expressed.
    private(set) var animatedScrolls = 0
    private(set) var stopScrollingCount = 0
    /// Lets a test grow the content exactly when the host is laid out, the way
    /// an older history page does when its rows are first realized.
    var onLayoutNow: ((FakeTranscriptScrollHost) -> Void)?
    /// Simulates UIKit's synchronous `scrollViewDidScroll` callback firing from
    /// inside a programmatic scroll, before the deceleration flag clears.
    var onProgrammaticScroll: ((FakeTranscriptScrollHost) -> Void)?

    func layoutNow() {
        layoutCount += 1
        onLayoutNow?(self)
    }

    func scrollToRowBottom(_ index: Int, animated: Bool) {
        guard !animated else {
            animatedScrolls += 1
            onProgrammaticScroll?(self)
            return
        }
        contentOffsetY = clamped(bottomOffsetY)
        onProgrammaticScroll?(self)
    }

    func setOffsetY(_ y: CGFloat, animated: Bool) {
        guard !animated else {
            animatedScrolls += 1
            onProgrammaticScroll?(self)
            return
        }
        contentOffsetY = clamped(y)
        onProgrammaticScroll?(self)
    }

    func stopScrolling() {
        stopScrollingCount += 1
        isDecelerating = false
        onProgrammaticScroll?(self)
    }

    var metrics: TranscriptScrollMetrics {
        TranscriptScrollMetrics(
            viewportHeight: viewportHeight,
            contentHeight: contentHeight,
            adjustedTopInset: adjustedTopInset,
            adjustedBottomInset: adjustedBottomInset,
            contentOffsetY: contentOffsetY,
            isUserInteracting: isUserInteracting,
            hasRows: true
        )
    }

    private func clamped(_ y: CGFloat) -> CGFloat {
        let minimum = -adjustedTopInset
        let maximum = max(minimum, contentHeight - viewportHeight + adjustedBottomInset)
        return min(max(y, minimum), maximum)
    }
}

/// Executes an anchor request the way the coordinator does.
@MainActor
private func apply(
    _ request: TranscriptAnchorScrollRequest,
    to host: FakeTranscriptScrollHost,
    lastRowIndex: Int? = 0
) {
    switch request {
    case .none:
        break
    case .convergeImmediately, .scheduleConverge:
        TranscriptBottomConvergence.convergeImmediately(host: host, lastRowIndex: lastRowIndex)
    case .animateToBottom:
        TranscriptBottomConvergence.animateToBottom(host: host, lastRowIndex: lastRowIndex)
    case .cancelProgrammaticScroll:
        host.stopScrolling()
    }
}

// MARK: - Anchor state machine

@Suite("Transcript scroll anchor")
@MainActor
struct TranscriptScrollAnchorTests {
    @Test("initial anchoring waits for real bounds, then survives idle self-sizing growth")
    func initialAnchoringSurvivesIdleSelfSizing() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()

        // `updateUIView` fires on a zero-bounds view: nothing may scroll yet.
        let anchorRequest = anchor.handle(.rowsReady, metrics: host.metrics)
        #expect(anchorRequest == .none)
        #expect(anchor.state == .awaitingInitialLayout)
        #expect(anchor.isNearBottom)

        // Real bounds arrive: the first bottom anchor runs immediately.
        host.viewportHeight = 600
        host.contentHeight = 88 // two estimated 44pt rows
        apply(anchor.handle(.layoutGeometryChanged, metrics: host.metrics), to: host, lastRowIndex: 1)
        #expect(anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)

        // Idle session: `UIHostingConfiguration` rows expand from their estimate.
        // The old `lastShowsWorking || lastIsRunning` gate is what dropped this.
        host.contentHeight = 1_800
        apply(anchor.handle(.layoutGeometryChanged, metrics: host.metrics), to: host, lastRowIndex: 1)
        #expect(anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)

        // The composer safe-area inset mounts: only the inset changed.
        host.adjustedBottomInset = 96
        apply(anchor.handle(.layoutGeometryChanged, metrics: host.metrics), to: host, lastRowIndex: 1)
        #expect(host.distanceFromBottom <= 1)
        #expect(anchor.isNearBottom)
        #expect(!anchor.hasUnreadBelow)
    }

    @Test("Jump-to-Bottom rejects the stale estimate and converges after mid-animation sizing")
    func jumpConvergesAfterMidAnimationSizing() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host, lastRowIndex: 8)
        #expect(anchor.state == .pinnedToBottom)

        // The reader scrolls up, so the control appears.
        host.isUserInteracting = true
        host.contentOffsetY = 400
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)
        #expect(!anchor.isNearBottom)

        // The jump animates instead of teleporting on a stale offset.
        host.isUserInteracting = false
        let jump = anchor.handle(.jumpRequested, metrics: host.metrics)
        #expect(jump == .animateToBottom)
        #expect(anchor.state == .jumpingToBottom)
        #expect(anchor.isNearBottom) // the control hides at once and never flickers
        apply(jump, to: host, lastRowIndex: 8)

        // Programmatic animation frames are not reader intent.
        host.contentOffsetY = 700
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .jumpingToBottom)
        #expect(anchor.isNearBottom)

        // Rows self-size mid-animation: geometry must not fight the animation.
        host.contentHeight = 2_600
        let anchorRequest = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(anchorRequest == .none)
        #expect(anchor.state == .jumpingToBottom)

        // The animation stopped on the pre-scroll estimate; reconciliation lands it.
        host.contentOffsetY = 1_400
        let reconcile = anchor.handle(.animationEnded, metrics: host.metrics)
        #expect(reconcile == .convergeImmediately)
        apply(reconcile, to: host, lastRowIndex: 8)
        #expect(anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
    }

    @Test("a user drag outranks an in-flight programmatic jump")
    func userDragOutranksJump() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 400
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        apply(anchor.handle(.jumpRequested, metrics: host.metrics), to: host)
        #expect(anchor.state == .jumpingToBottom)

        host.isUserInteracting = true
        let anchorRequest = anchor.handle(.willBeginDragging, metrics: host.metrics)
        #expect(anchorRequest == .cancelProgrammaticScroll)
        host.contentOffsetY = 900
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)

        // No automatic re-jump while the reader owns the position.
        let secondRequest = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(secondRequest == .none)
        #expect(host.contentOffsetY == 900)
    }

    @Test("composer inset changes re-pin only while pinned")
    func composerInsetResizeObeysAnchor() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)

        // Pinned: a taller composer changes `adjustedContentInset.bottom` only.
        host.adjustedBottomInset = 120
        apply(anchor.handle(.layoutGeometryChanged, metrics: host.metrics), to: host)
        #expect(host.distanceFromBottom <= 1)

        // Reading: the same inset change must not move the reader.
        host.isUserInteracting = true
        host.contentOffsetY = 200
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .readingHistory)

        host.adjustedBottomInset = 200
        let anchorRequest = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(anchorRequest == .none)
        #expect(host.contentOffsetY == 200)
    }

    @Test("new tail content while reading raises the unread marker and never scrolls")
    func appendedContentWhileReadingRaisesUnreadMarker() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 0
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .readingHistory)

        host.contentHeight = 2_400
        let anchorRequest = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(anchorRequest == .none)
        #expect(anchor.hasUnreadBelow)
        #expect(host.contentOffsetY == 0)

        // Returning to the bottom clears the marker and re-pins.
        host.isUserInteracting = true
        host.contentOffsetY = host.bottomOffsetY
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .pinnedToBottom)
        #expect(!anchor.hasUnreadBelow)
    }

    @Test("append while pinned coalesces into one scheduled convergence")
    func appendWhilePinnedSchedulesConverge() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.contentHeight = 2_200
        let anchorRequest = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(anchorRequest == .scheduleConverge)
        #expect(anchor.state == .pinnedToBottom)
    }

    @Test("an in-place update while pinned re-pins even without a tail change")
    func rowsReadyWhilePinnedRePins() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(host.distanceFromBottom <= 1)
        let anchoredOffset = host.contentOffsetY

        // A reconfigured row grew in place: no append, no live growth.
        host.contentHeight = 2_120
        let request = anchor.handle(.rowsReady, metrics: host.metrics)
        #expect(request == .convergeImmediately)
        apply(request, to: host)
        #expect(host.distanceFromBottom <= 1)

        // While the reader is still interacting, the same update must not fight
        // the gesture even though the anchor is pinned.
        host.isUserInteracting = true
        host.contentOffsetY = anchoredOffset
        host.contentHeight = 2_400
        let draggingRequest = anchor.handle(.rowsReady, metrics: host.metrics)
        #expect(draggingRequest == .none)
        #expect(host.contentOffsetY == anchoredOffset)
        #expect(anchor.state == .pinnedToBottom)
    }

    @Test("a jump requested at the bottom settles instead of animating forever")
    func jumpAtBottomSettles() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 400
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .readingHistory)

        // Content shrank under the reader, so the reader already sits at the end.
        host.contentHeight = 1_000
        host.contentOffsetY = host.bottomOffsetY
        let request = anchor.handle(.jumpRequested, metrics: host.metrics)
        #expect(request == .none)
        // An animation here would never fire `scrollViewDidEndScrollingAnimation`,
        // so the anchor must settle rather than stay mid-jump forever.
        #expect(anchor.state == .pinnedToBottom)

        // Pinned again: the next append converges.
        host.contentHeight = 1_200
        let appendRequest = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(appendRequest == .scheduleConverge)
    }

    @Test("a jump whose animation already landed settles on the next geometry change")
    func landedJumpSettlesOnGeometryChange() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 400
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        apply(anchor.handle(.jumpRequested, metrics: host.metrics), to: host)
        #expect(anchor.state == .jumpingToBottom)

        // The content shrank under the animation, so it now ends at the bottom
        // without a completion callback that could still arrive.
        host.contentHeight = 1_000
        host.contentOffsetY = host.bottomOffsetY
        let request = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(request == .none)
        #expect(anchor.state == .pinnedToBottom)
        #expect(anchor.isNearBottom)
    }

    @Test("willEndDragging decides the pin intent from the projected offset")
    func willEndDraggingDecidesPinIntent() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 400
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)

        // A downward fling that will land at the bottom pins.
        let down = anchor.handle(
            .willEndDragging(velocityY: 2, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(down == .none)
        #expect(anchor.state == .pinnedToBottom)

        // A downward drag that will land 400pt short stays in reading.
        host.isUserInteracting = true
        host.contentOffsetY = 0
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)
        _ = anchor.handle(
            .willEndDragging(velocityY: 0.5, targetOffsetY: 1_000),
            metrics: host.metrics
        )
        #expect(anchor.state == .readingHistory)

        // An upward fling always stays in reading.
        _ = anchor.handle(
            .willEndDragging(velocityY: -3, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(anchor.state == .readingHistory)
    }

    @Test("session reset waits for the next valid layout before anchoring")
    func sessionResetWaitsForNextLayout() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        let anchorRequest = anchor.handle(.reset, metrics: .empty)
        #expect(anchorRequest == .none)
        #expect(anchor.state == .awaitingInitialLayout)
        #expect(anchor.isNearBottom)
        #expect(!anchor.hasUnreadBelow)

        // The replacement view still has no rows and no bounds.
        var metrics = host.metrics
        metrics.hasRows = false
        let secondRequest = anchor.handle(.layoutGeometryChanged, metrics: metrics)
        #expect(secondRequest == .none)
        #expect(anchor.state == .awaitingInitialLayout)

        // Rows and bounds arrive: anchor on the first valid layout.
        let request = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(request == .convergeImmediately)
        apply(request, to: host)
        #expect(anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
    }
}

// MARK: - Geometry sampling

@Suite("Transcript geometry sampling")
@MainActor
struct TranscriptGeometrySamplerTests {
    @Test("reports content height growing from zero")
    func reportsContentHeightGrowthFromZero() {
        var sampler = TranscriptGeometrySampler()
        let firstSample = sampler.consume(
            viewportHeight: 0,
            contentHeight: 0,
            adjustedTopInset: 0,
            adjustedBottomInset: 0
        )
        #expect(firstSample)
        let unchangedSample = sampler.consume(
            viewportHeight: 0,
            contentHeight: 0,
            adjustedTopInset: 0,
            adjustedBottomInset: 0
        )
        #expect(!unchangedSample)
        let viewportSample = sampler.consume(
            viewportHeight: 600,
            contentHeight: 0,
            adjustedTopInset: 0,
            adjustedBottomInset: 0
        )
        #expect(viewportSample)
        // The old sampler gated this transition on `lastContentHeight > 0`.
        let growthFromZero = sampler.consume(
            viewportHeight: 600,
            contentHeight: 88,
            adjustedTopInset: 0,
            adjustedBottomInset: 0
        )
        #expect(growthFromZero)
        let settledSample = sampler.consume(
            viewportHeight: 600,
            contentHeight: 88,
            adjustedTopInset: 0,
            adjustedBottomInset: 0
        )
        #expect(!settledSample)
        let insetSample = sampler.consume(
            viewportHeight: 600,
            contentHeight: 88,
            adjustedTopInset: 0,
            adjustedBottomInset: 34
        )
        #expect(insetSample)
    }

    @Test("collection view funnels viewport and inset changes through one hook")
    func collectionViewForwardsGeometrySignals() {
        var config = UICollectionLayoutListConfiguration(appearance: .plain)
        config.showsSeparators = false
        let layout = UICollectionViewCompositionalLayout.list(using: config)
        let collectionView = TranscriptUIKitCollectionView(
            frame: CGRect(x: 0, y: 0, width: 390, height: 100),
            collectionViewLayout: layout
        )
        var changes = 0
        collectionView.onLayoutGeometryChanged = { changes += 1 }

        collectionView.sampleLayoutGeometry()
        #expect(changes >= 1)
        let afterFirstSample = changes
        collectionView.sampleLayoutGeometry()
        #expect(changes == afterFirstSample)

        collectionView.frame = CGRect(x: 0, y: 0, width: 390, height: 700)
        collectionView.sampleLayoutGeometry()
        #expect(changes > afterFirstSample)

        let afterViewport = changes
        collectionView.contentInset = UIEdgeInsets(top: 0, left: 0, bottom: 48, right: 0)
        collectionView.adjustedContentInsetDidChange()
        #expect(changes > afterViewport)
    }

    @Test("collection view applies composer bottom inset and notifies anchor")
    func collectionViewAppliesComposerBottomInset() {
        var config = UICollectionLayoutListConfiguration(appearance: .plain)
        config.showsSeparators = false
        let layout = UICollectionViewCompositionalLayout.list(using: config)
        let collectionView = TranscriptUIKitCollectionView(
            frame: CGRect(x: 0, y: 0, width: 390, height: 844),
            collectionViewLayout: layout
        )
        var changes = 0
        collectionView.onLayoutGeometryChanged = { changes += 1 }

        collectionView.applyBottomContentInset(-12)
        #expect(collectionView.contentInset.bottom == TranscriptUIKitCollectionView.baseBottomContentInset)
        #expect(collectionView.verticalScrollIndicatorInsets.bottom == TranscriptUIKitCollectionView.baseBottomContentInset)
        let afterBase = changes
        #expect(afterBase >= 1)

        // Sub-pixel jitter does not re-trigger geometry convergence.
        collectionView.applyBottomContentInset(0.2)
        #expect(changes == afterBase)

        // Mounting the composer (input bar + model picker) grows both insets
        // and notifies the anchor so a pinned transcript stays above the bar.
        collectionView.applyBottomContentInset(98)
        #expect(collectionView.contentInset.bottom == TranscriptUIKitCollectionView.baseBottomContentInset + 98)
        #expect(collectionView.verticalScrollIndicatorInsets.bottom == TranscriptUIKitCollectionView.baseBottomContentInset + 98)
        #expect(changes > afterBase)
    }
}

// MARK: - Coordinator wiring

@Suite("Transcript coordinator anchoring", .serialized)
@MainActor
struct TranscriptCoordinatorAnchoringTests {
    private func makeCoordinator(
        bridge: AppStateBridge,
        host: FakeTranscriptScrollHost,
        isNearBottom: Binding<Bool> = .constant(true),
        hasUnreadBelow: Binding<Bool> = .constant(false)
    ) -> (TranscriptCollectionView.Coordinator, TranscriptUIKitCollectionView) {
        var config = UICollectionLayoutListConfiguration(appearance: .plain)
        config.showsSeparators = false
        let layout = UICollectionViewCompositionalLayout.list(using: config)
        let collectionView = TranscriptUIKitCollectionView(
            frame: .zero,
            collectionViewLayout: layout
        )
        let coordinator = TranscriptCollectionView.Coordinator(
            bridge: bridge,
            hostId: "host-local",
            sessionId: "session-idle",
            isNearBottom: isNearBottom,
            hasUnreadBelow: hasUnreadBelow
        )
        coordinator.configure(collectionView: collectionView, scrollHost: host)
        return (coordinator, collectionView)
    }

    private func update(
        _ coordinator: TranscriptCollectionView.Coordinator,
        _ bridge: AppStateBridge,
        sessionId: String = "session-idle",
        trigger: Int = 0
    ) {
        coordinator.update(
            bridge: bridge,
            reasoningVisible: false,
            hostId: "host-local",
            sessionId: sessionId,
            scrollToBottomTrigger: trigger
        )
    }

    @Test("opening an idle conversation lands and stays at the bottom")
    func idleConversationStaysAtBottom() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }

        // `updateUIView` runs before the view has bounds: rows are applied but
        // the anchor waits instead of flipping a one-shot initial-scroll flag.
        update(coordinator, bridge)
        #expect(coordinator.anchor.state == .awaitingInitialLayout)
        #expect(host.contentOffsetY == 0)

        // Real bounds arrive.
        host.viewportHeight = 844
        host.contentHeight = 88
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)

        // Idle self-sizing expands the rows; the transcript re-pins even though
        // the session is not running.
        host.contentHeight = 1_800
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
        #expect(coordinator.anchor.isNearBottom)

        // The composer safe-area inset changes on its own.
        host.adjustedBottomInset = 96
        coordinator.handleLayoutGeometryChanged()
        #expect(host.distanceFromBottom <= 1)
    }

    @Test("Jump-to-Bottom reaches the real bottom through mid-animation self-sizing")
    func jumpToBottomReachesRealBottom() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // The reader drags up: `pinnedToBottom` gives way to `readingHistory`.
        host.isUserInteracting = true
        host.contentOffsetY = 0
        coordinator.scrollViewDidScroll(collectionView)
        #expect(coordinator.anchor.state == .readingHistory)

        // Tapping the control animates instead of teleporting on a stale offset.
        host.isUserInteracting = false
        update(coordinator, bridge, trigger: 1)
        #expect(coordinator.anchor.state == .jumpingToBottom)
        #expect(host.animatedScrolls == 1)

        // Unrealized rows self-size mid-animation and programmatic frames arrive.
        host.contentHeight = 2_600
        host.contentOffsetY = 500
        coordinator.scrollViewDidScroll(collectionView)
        #expect(coordinator.anchor.state == .jumpingToBottom)

        // The animation stops on the estimate; completion reconciles to the end.
        host.contentOffsetY = 1_200
        coordinator.scrollViewDidEndScrollingAnimation(collectionView)
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
    }

    @Test("a drag during a jump hands the position back to the reader")
    func dragDuringJumpWins() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)
        host.isUserInteracting = true
        host.contentOffsetY = 200
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        update(coordinator, bridge, trigger: 1)
        #expect(coordinator.anchor.state == .jumpingToBottom)

        host.isUserInteracting = true
        coordinator.scrollViewWillBeginDragging(collectionView)
        #expect(host.stopScrollingCount == 1)
        host.contentOffsetY = 0
        coordinator.scrollViewDidScroll(collectionView)
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.animatedScrolls == 1)
    }

    @Test("switching sessions resets the anchor and re-anchors on the next layout")
    func sessionSwitchResetsAnchor() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // The replacement view starts without bounds.
        host.viewportHeight = 0
        update(coordinator, bridge, sessionId: "session-other")
        #expect(coordinator.anchor.state == .awaitingInitialLayout)

        host.viewportHeight = 844
        host.contentHeight = 1_800
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
    }

    @Test("prepending older history preserves the reader's offset")
    func prependPreservesReaderOffset() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 2_000
        update(coordinator, bridge)

        // Reading older history.
        host.isUserInteracting = true
        host.contentOffsetY = 200
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        let dataSource = try #require(coordinator.dataSource)
        var snapshot = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
        snapshot.appendSections([0])
        snapshot.appendItems([.message("older-page")], toSection: 0)
        // The older page only materializes during layout.
        host.onLayoutNow = { $0.contentHeight = 2_600 }
        coordinator.applyPrependPreservingOffset(snapshot: snapshot, dataSource: dataSource)

        #expect(host.contentOffsetY == 800)
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("a synchronous scroll callback inside a programmatic scroll is not a drag")
    func programmaticScrollCallbackIsNotReaderIntent() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)

        host.isUserInteracting = true
        host.contentOffsetY = 200
        coordinator.scrollViewDidScroll(collectionView)
        #expect(coordinator.anchor.state == .readingHistory)

        // UIKit reports the deceleration flag as still set while the jump cancels
        // momentum and delivers `scrollViewDidScroll` synchronously from inside
        // `setContentOffset`. That frame must not be read as a reader drag.
        host.isUserInteracting = true
        host.isDecelerating = true
        host.onProgrammaticScroll = { [weak coordinator, weak collectionView] _ in
            guard let coordinator, let collectionView else { return }
            coordinator.scrollViewDidScroll(collectionView)
        }
        defer { host.onProgrammaticScroll = nil }

        update(coordinator, bridge, trigger: 1)
        #expect(host.animatedScrolls == 1)
        #expect(coordinator.anchor.state == .jumpingToBottom)
    }

    @Test("a stale near-bottom report does not outlive a later jump")
    func staleReportDoesNotOutliveJump() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let box = BindingBox(isNearBottom: true, hasUnreadBelow: false)
        let (coordinator, collectionView) = makeCoordinator(
            bridge: bridge,
            host: host,
            isNearBottom: Binding(get: { box.isNearBottom }, set: { box.isNearBottom = $0 }),
            hasUnreadBelow: Binding(get: { box.hasUnreadBelow }, set: { box.hasUnreadBelow = $0 })
        )
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)

        // Same frame: the drag schedules a false report, then the jump wins.
        host.isUserInteracting = true
        host.contentOffsetY = 0
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        update(coordinator, bridge, trigger: 1)

        // Give the coalesced delivery time to run; the anchor is mid-jump, so the
        // reader is near the bottom and the control stays hidden.
        try await Task.sleep(nanoseconds: 150_000_000)
        #expect(box.isNearBottom)
        #expect(coordinator.anchor.state == .jumpingToBottom)
    }

    @Test("a jump that converges during pre-animation layout settles immediately")
    func jumpConvergedDuringLayoutSettlesToPinned() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)

        host.isUserInteracting = true
        host.contentOffsetY = 200
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // Pre-animation layout shrinks content so the viewport already sits at
        // the bottom; no scroll animation starts, so the anchor must settle
        // straight to `.pinnedToBottom` instead of waiting forever.
        host.onLayoutNow = { $0.contentHeight = 1_044 }
        defer { host.onLayoutNow = nil }

        update(coordinator, bridge, trigger: 1)
        #expect(host.animatedScrolls == 0)
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(coordinator.anchor.isNearBottom)
    }

    @Test("reader expansion from pinned-to-bottom switches to readingHistory without yanking to bottom")
    func readerExpansionTransitionsOutOfPinnedWithoutYanking() {
        var anchor = TranscriptScrollAnchor()
        let bottomMetrics = TranscriptScrollMetrics(
            viewportHeight: 844,
            contentHeight: 1_800,
            adjustedTopInset: 0,
            adjustedBottomInset: 100,
            contentOffsetY: 1_056,
            isUserInteracting: false,
            hasRows: true
        )
        _ = anchor.handle(.rowsReady, metrics: bottomMetrics)
        #expect(anchor.state == .pinnedToBottom)

        let req = anchor.handle(.readerToggledExpansion, metrics: bottomMetrics)
        #expect(req == .none)
        #expect(anchor.state == .readingHistory)

        // Subsequent self-sizing growth from the expanded disclosure must not
        // pull the viewport back to the bottom.
        var grown = bottomMetrics
        grown.contentHeight += 240
        let afterGrowth = anchor.handle(.layoutGeometryChanged, metrics: grown)
        #expect(afterGrowth == .none)
        #expect(anchor.state == .readingHistory)
    }

    @Test("reader expansion cancels an in-flight jump animation")
    func readerExpansionCancelsInFlightJump() {
        var anchor = TranscriptScrollAnchor()
        let readingMetrics = TranscriptScrollMetrics(
            viewportHeight: 844,
            contentHeight: 2_000,
            adjustedTopInset: 0,
            adjustedBottomInset: 100,
            contentOffsetY: 100,
            isUserInteracting: false,
            hasRows: true
        )
        _ = anchor.handle(.rowsReady, metrics: readingMetrics)
        _ = anchor.handle(.jumpRequested, metrics: readingMetrics)
        #expect(anchor.state == .jumpingToBottom)

        let req = anchor.handle(.readerToggledExpansion, metrics: readingMetrics)
        #expect(req == .cancelProgrammaticScroll)
        #expect(anchor.state == .readingHistory)
    }
}

/// Observable stand-in for a SwiftUI `@State` pair.
@MainActor
private final class BindingBox {
    var isNearBottom: Bool
    var hasUnreadBelow: Bool

    init(isNearBottom: Bool, hasUnreadBelow: Bool) {
        self.isNearBottom = isNearBottom
        self.hasUnreadBelow = hasUnreadBelow
    }
}
