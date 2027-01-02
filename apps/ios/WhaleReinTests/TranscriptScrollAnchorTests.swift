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
    var isDraggingOverride: Bool?
    var isDragging: Bool { isDraggingOverride ?? isUserInteracting }
    var isDecelerating = false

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
            isDragging: isDragging,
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

    @Test("tail growth while near-bottom reading reveals the jump control")
    func appendedContentWhileNearBottomReadingRefreshesReports() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 844
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // A small upward drag is beyond pinThreshold (40) but still within
        // nearBottomThreshold (100): reading history with the control hidden.
        host.isUserInteracting = true
        host.contentOffsetY = 1_096
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .readingHistory)
        #expect(anchor.isNearBottom)

        // The tail grows by 150pt while the reader stays put, so the reader is
        // now 210pt from the bottom. The control must appear and the unread
        // marker must remain.
        host.contentHeight = 2_150
        let request = anchor.handle(.contentAppended, metrics: host.metrics)

        #expect(request == .none)
        #expect(anchor.state == .readingHistory)
        #expect(anchor.distanceFromBottom == 210)
        #expect(!anchor.isNearBottom)
        #expect(anchor.hasUnreadBelow)
    }

    @Test("layout growth while near-bottom reading refreshes the reported distance")
    func layoutGrowthWhileNearBottomReadingRefreshesReports() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 844
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        host.isUserInteracting = true
        host.contentOffsetY = 1_096
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        host.isUserInteracting = false
        #expect(anchor.state == .readingHistory)
        #expect(anchor.isNearBottom)

        // A reflowed row grows in place far beyond the near-bottom band.
        host.contentHeight = 2_150
        _ = anchor.handle(.layoutGeometryChanged, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)
        #expect(anchor.distanceFromBottom == 210)
        #expect(!anchor.isNearBottom)

        // The same holds for a reconfigured-row update.
        host.contentHeight = 2_300
        _ = anchor.handle(.rowsReady, metrics: host.metrics)
        #expect(anchor.distanceFromBottom == 360)
        #expect(!anchor.isNearBottom)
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

    @Test("offset preservation prefers per-row geometry and clamps to the scroll range")
    func offsetPreservationUsesRowGeometryWhenAvailable() {
        // Old anchor row minY 400 at offset 600 (200pt above the viewport);
        // after the head trim the row starts at 0, so the offset becomes 200
        // even if the total content delta also includes tail growth.
        #expect(
            TranscriptOffsetPreservation.offset(
                oldOffset: 600,
                contentDelta: -300,
                anchorInViewport: -200,
                newAnchorMinY: 0,
                minOffset: 0,
                maxOffset: 2_000
            ) == 200
        )
        // Without per-row geometry, a pure trim falls back to the total delta.
        #expect(
            TranscriptOffsetPreservation.offset(
                oldOffset: 600,
                contentDelta: -400,
                anchorInViewport: nil,
                newAnchorMinY: nil,
                minOffset: 0,
                maxOffset: 2_000
            ) == 200
        )
        // When the tail also grew, the caller isolates the head-trim delta so
        // a nil-geometry fallback never absorbs appended height.
        #expect(
            TranscriptOffsetPreservation.offset(
                oldOffset: 600,
                contentDelta: -100,
                anchorInViewport: nil,
                newAnchorMinY: nil,
                minOffset: 0,
                maxOffset: 2_000,
                fallbackDelta: -400
            ) == 200
        )
        // Both the anchors and the legs are clamped to the scrollable range.
        #expect(
            TranscriptOffsetPreservation.offset(
                oldOffset: 600,
                contentDelta: -400,
                anchorInViewport: -200,
                newAnchorMinY: 0,
                minOffset: 0,
                maxOffset: 100
            ) == 100
        )
        #expect(
            TranscriptOffsetPreservation.offset(
                oldOffset: 100,
                contentDelta: -500,
                anchorInViewport: 50,
                newAnchorMinY: 0,
                minOffset: -40,
                maxOffset: 2_000
            ) == -40
        )
    }

    @Test("head-trim anchors the first visible surviving row and only then a message fallback")
    func headTrimAnchorUsesVisibleRowThenMessageFallback() {
        let oldRowIds: [TranscriptRowID] = [.message("m1"), .message("m2"), .message("m3")]
        let frames: [TranscriptRowID: CGRect] = [
            .message("m1"): CGRect(x: 0, y: 0, width: 100, height: 400),
            .message("m2"): CGRect(x: 0, y: 400, width: 100, height: 300),
            .message("m3"): CGRect(x: 0, y: 700, width: 100, height: 200),
        ]
        let reader = TranscriptVisibleRowAnchor.select(
            oldRowIds: oldRowIds,
            survivingRowIds: [.message("m2"), .message("m3")],
            oldOffsetY: 600,
            frame: { frames[$0] }
        )
        #expect(reader == .init(rowId: .message("m2"), inViewport: -200))

        // The offscreen m1 is gone; the first visible surviving row is m2, not
        // an arbitrary first message.
        let visible = TranscriptHeadTrimAnchor.select(
            oldRowIds: oldRowIds,
            newRowIds: [.message("m2"), .message("m3")],
            oldOffsetY: 600,
            frame: { frames[$0] }
        )
        #expect(visible == reader)

        // No surviving row is visible at offset 900: fall back to the first
        // surviving message and retain its geometry when present.
        let fallback = TranscriptHeadTrimAnchor.select(
            oldRowIds: oldRowIds,
            newRowIds: [.message("m2"), .message("m3")],
            oldOffsetY: 900,
            frame: { frames[$0] }
        )
        #expect(fallback?.rowId == .message("m2"))
        #expect(fallback?.inViewport == -500)

        // Without layout attributes the fallback stays a message row with no
        // viewport geometry, so the coordinator can use its trim-only delta.
        let noGeometry = TranscriptHeadTrimAnchor.select(
            oldRowIds: oldRowIds,
            newRowIds: [.message("m2"), .message("m3")],
            oldOffsetY: 600,
            frame: { _ in nil }
        )
        #expect(noGeometry?.rowId == .message("m2"))
        #expect(noGeometry?.inViewport == nil)

        // A visible history header survives and is preferred over the first
        // message, matching the reader-anchor selector.
        let withHeader = TranscriptHeadTrimAnchor.select(
            oldRowIds: [.historyHeader, .message("m1"), .message("m2")],
            newRowIds: [.historyHeader, .message("m2")],
            oldOffsetY: 0,
            frame: { rowId in
                switch rowId {
                case .historyHeader: CGRect(x: 0, y: 0, width: 100, height: 40)
                case .message("m2"): CGRect(x: 0, y: 60, width: 100, height: 200)
                default: nil
                }
            }
        )
        #expect(withHeader?.rowId == .historyHeader)
        #expect(withHeader?.inViewport == 0)

        // No surviving message means no head-trim anchor at all.
        let none = TranscriptHeadTrimAnchor.select(
            oldRowIds: [.message("m1")],
            newRowIds: [.message("m9")],
            oldOffsetY: 0,
            frame: { _ in nil }
        )
        #expect(none == nil)
    }

    @Test("non-user didScroll while pinned never drops nearBottom and schedules convergence")
    func nonUserDidScrollWhilePinnedKeepsNearBottomAndConverges() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // Content grows far past nearBottomThreshold without user interaction.
        host.contentHeight = 2_500
        let request = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(request == .scheduleConverge)
        #expect(anchor.state == .pinnedToBottom)
        #expect(anchor.isNearBottom)
        #expect(!anchor.hasUnreadBelow)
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
        collectionView.onLayoutGeometryChanged = { _, _ in changes += 1 }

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
        collectionView.onLayoutGeometryChanged = { _, _ in changes += 1 }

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

    @Test("keyboard overlap computes exact intersection without double counting")
    func keyboardOverlapAvoidsDoubleCounting() {
        let screen = CGRect(x: 0, y: 0, width: 390, height: 844)
        let keyboard = CGRect(x: 0, y: 544, width: 390, height: 300)

        // Collection view already shrunk above the keyboard: overlap is 0.
        let shrunk = CGRect(x: 0, y: 0, width: 390, height: 544)
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: shrunk,
                keyboardEndFrame: keyboard,
                screenBounds: screen
            ) == 0
        )

        // Collection view extends behind the keyboard: exact overlap is 300.
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: screen,
                keyboardEndFrame: keyboard,
                screenBounds: screen
            ) == 300
        )

        // Keyboard dismissed below the screen: overlap is 0.
        let dismissed = CGRect(x: 0, y: 844, width: 390, height: 300)
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: screen,
                keyboardEndFrame: dismissed,
                screenBounds: screen
            ) == 0
        )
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
        hasUnreadBelow: Binding<Bool> = .constant(false),
        onInitialLayoutReady: (() -> Void)? = nil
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
            hasUnreadBelow: hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady
        )
        coordinator.configure(collectionView: collectionView, scrollHost: host)
        return (coordinator, collectionView)
    }

    private func update(
        _ coordinator: TranscriptCollectionView.Coordinator,
        _ bridge: AppStateBridge,
        sessionId: String = "session-idle",
        reasoningVisible: Bool = false,
        trigger: Int = 0
    ) {
        coordinator.update(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: "host-local",
            sessionId: sessionId,
            scrollToBottomTrigger: trigger
        )
    }

    private func textItem(
        _ id: String,
        _ text: String,
        role: ItemRole = .user,
        at unixMs: Int64
    ) -> TimelineItem {
        TimelineItem(
            itemId: id,
            role: role,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "\(id)-text",
                    streaming: false,
                    payload: .text(text: text)
                )
            ],
            authoredAtUnixMs: unixMs,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: false
        )
    }

    private func reasoningItem(
        _ id: String,
        _ text: String,
        at unixMs: Int64
    ) -> TimelineItem {
        TimelineItem(
            itemId: id,
            role: .assistant,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "\(id)-reasoning",
                    streaming: false,
                    payload: .reasoning(text: text)
                )
            ],
            authoredAtUnixMs: unixMs,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: true
        )
    }

    private func drainMainQueue() async {
        await withCheckedContinuation { continuation in
            DispatchQueue.main.async {
                continuation.resume()
            }
        }
    }

    @Test("opening an idle conversation lands and stays at the bottom")
    func idleConversationStaysAtBottom() async throws {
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
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)

        // Idle self-sizing expands the rows; the transcript re-pins even though
        // the session is not running.
        host.contentHeight = 1_800
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)
        #expect(coordinator.anchor.isNearBottom)

        // The composer safe-area inset changes on its own.
        host.adjustedBottomInset = 96
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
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
    func sessionSwitchResetsAnchor() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 1_800
        update(coordinator, bridge)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // The replacement view starts without bounds.
        host.viewportHeight = 0
        update(coordinator, bridge, sessionId: "session-other")
        #expect(coordinator.anchor.state == .awaitingInitialLayout)

        host.viewportHeight = 844
        host.contentHeight = 1_800
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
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
        coordinator.pagination.applyPrependPreservingOffset(snapshot: snapshot, dataSource: dataSource)

        #expect(host.contentOffsetY == 800)
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("older work folded into the first row preserves the reader's offset")
    func foldedWorkPrependPreservesReaderOffset() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let answer = TimelineItem(
            itemId: "answer",
            role: .assistant,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "answer-text",
                    streaming: false,
                    payload: .text(text: "all done")
                )
            ],
            authoredAtUnixMs: 1_000,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: false
        )
        snapshot.timeline = [answer]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_200
        update(coordinator, bridge)
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // Reading the answer in the middle of the viewport.
        host.isUserInteracting = true
        host.contentOffsetY = 100
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // The older page ends in a work-only step that folds into the already
        // visible answer row. No new row id appears; the row grows above the
        // visible text by the disclosure height when it lays out.
        let olderWork = TimelineItem(
            itemId: "older-work",
            role: .tool,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "older-work-tool",
                    streaming: false,
                    payload: .tool(
                        callId: "call-older-work",
                        name: "bash",
                        summary: nil,
                        state: .succeeded,
                        progress: nil,
                        failureCode: nil,
                        output: nil,
                        questions: [],
                        attachments: []
                    )
                )
            ],
            authoredAtUnixMs: 500,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: true
        )
        snapshot.timeline = [olderWork, answer]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))
        host.onLayoutNow = { $0.contentHeight += 120 }
        defer { host.onLayoutNow = nil }

        update(coordinator, bridge)

        // The visible answer must stay where the reader put it: the offset
        // absorbs the 120pt that grew above it.
        #expect(host.contentOffsetY == 220)
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("expanding a work disclosure while pinned switches to reading and stays in place")
    func expandingWorkDisclosureDoesNotYankToBottom() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let answer = TimelineItem(
            itemId: "answer",
            role: .assistant,
            state: .committed,
            blocks: [
                TimelineBlock(
                    blockId: "answer-text",
                    streaming: false,
                    payload: .text(text: "done")
                ),
                TimelineBlock(
                    blockId: "answer-tool",
                    streaming: false,
                    payload: .tool(
                        callId: "call-1",
                        name: "bash",
                        summary: nil,
                        state: .succeeded,
                        progress: nil,
                        failureCode: nil,
                        output: "ok",
                        questions: [],
                        attachments: []
                    )
                ),
            ],
            authoredAtUnixMs: 1_000,
            attemptId: nil,
            clientId: nil,
            operationId: nil,
            turnDurationMs: nil,
            isWorkOnly: false
        )
        snapshot.timeline = [answer]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 1_200
        update(coordinator, bridge)
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.contentOffsetY == 356)
        #expect(bridge.expandedBlockIds.isEmpty)

        // The disclosure opens and its self-sizing row grows by 80pt. Expanding
        // below the viewport must switch to history reading without jumping to
        // the new bottom; the row is reconfigured in place.
        host.onLayoutNow = { $0.contentHeight += 80 }
        defer { host.onLayoutNow = nil }
        coordinator.toggleBlockExpansion(rowId: .message("answer"), itemId: "answer", key: "answer")

        #expect(bridge.expandedBlockIds.contains("answer"))
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.contentOffsetY == 356, "expansion must not jump to the new bottom")
        #expect(coordinator.anchor.isNearBottom)
        let dataSource = try #require(coordinator.dataSource)
        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer")])

        // A nested work-step key takes the same row-relative reconfigure path.
        coordinator.toggleBlockExpansion(
            rowId: .message("answer"),
            itemId: "answer",
            key: "answer:t:answer-tool"
        )
        #expect(bridge.expandedBlockIds.contains("answer:t:answer-tool"))
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.contentOffsetY == 356)
        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer")])
    }

    @Test("dropping the oldest rows while reading history keeps the visible rows in place")
    func headTrimPreservesReaderOffset() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let first = textItem("m1", "first", at: 1_000)
        let second = textItem("m2", "second", at: 2_000)
        let third = textItem("m3", "third", at: 3_000)
        snapshot.timeline = [first, second, third]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge)
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // Core's resident window drops the oldest row at the cap. The removed
        // 400pt row sits above the viewport; the visible rows must not jump.
        snapshot.timeline = [second, third]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))
        host.onLayoutNow = { $0.contentHeight -= 400 }
        defer { host.onLayoutNow = nil }

        update(coordinator, bridge)

        #expect(
            host.contentOffsetY == 200,
            "dropping rows above the reader must shift the offset by the removed height"
        )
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

    @Test("hiding a middle reasoning-only row while reading history keeps visible rows in place")
    func reasoningTogglePreservesReaderOffsetForMiddleWorkRow() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let first = textItem("m1", "first", at: 1_000)
        let thinking = reasoningItem("thinking", "weighing the options", at: 2_000)
        let last = textItem("m2", "last", at: 3_000)
        snapshot.timeline = [first, thinking, last]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge, reasoningVisible: true)
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        let dataSource = try #require(coordinator.dataSource)
        #expect(
            dataSource.snapshot().itemIdentifiers
                == [.message("m1"), .message("thinking"), .message("m2")]
        )

        // Reading history with the middle reasoning-only row above the viewport.
        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // Turning Reasoning off removes that 240pt row above the reader.
        host.onLayoutNow = { $0.contentHeight -= 240 }
        defer { host.onLayoutNow = nil }
        update(coordinator, bridge, reasoningVisible: false)

        #expect(dataSource.snapshot().itemIdentifiers == [.message("m1"), .message("m2")])
        #expect(
            host.contentOffsetY == 360,
            "the surviving visible row must stay at its old viewport position"
        )
        #expect(coordinator.anchor.state == .readingHistory)

        // Turning Reasoning back on restores the row and the reader's offset.
        host.onLayoutNow = { $0.contentHeight += 240 }
        update(coordinator, bridge, reasoningVisible: true)

        #expect(
            dataSource.snapshot().itemIdentifiers
                == [.message("m1"), .message("thinking"), .message("m2")]
        )
        #expect(host.contentOffsetY == 600)
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("hiding folded reasoning that shrinks the first row keeps the reader's position")
    func reasoningTogglePreservesReaderOffsetForLeadingWorkShrink() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let thinking = reasoningItem("thinking", "weighing the options", at: 1_000)
        let answer = textItem("answer", "all done", role: .assistant, at: 2_000)
        let next = textItem("m2", "next", at: 3_000)
        snapshot.timeline = [thinking, answer, next]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge, reasoningVisible: true)
        coordinator.handleLayoutGeometryChanged()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        let dataSource = try #require(coordinator.dataSource)
        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer"), .message("m2")])

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // The leading reasoning folded into the first row was 160pt above the
        // reader and disappears when Reasoning is turned off.
        host.onLayoutNow = { $0.contentHeight -= 160 }
        defer { host.onLayoutNow = nil }
        update(coordinator, bridge, reasoningVisible: false)

        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer"), .message("m2")])
        #expect(
            host.contentOffsetY == 440,
            "shrinking folded leading work above the reader must not move the viewport"
        )
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("head trim with a tail append isolates the trim shift when geometry is unavailable")
    func headTrimWithTailAppendDoesNotAbsorbAppendDelta() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        snapshot.timeline = [
            textItem("m1", "first", at: 1_000),
            textItem("m2", "second", at: 2_000),
            textItem("m3", "third", at: 3_000),
        ]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge)
        coordinator.handleLayoutGeometryChanged()
        let dataSource = try #require(coordinator.dataSource)

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // The oldest 400pt row is dropped and a 300pt tail row is appended in
        // the same update. With no layout geometry for the fallback anchor,
        // the offset must absorb only the -400 trim, not the -400 + 300 total.
        var layouts = 0
        host.onLayoutNow = { host in
            layouts += 1
            if layouts == 1 {
                host.contentHeight -= 400
            } else {
                host.contentHeight += 300
            }
        }
        defer { host.onLayoutNow = nil }
        snapshot.timeline = [
            textItem("m2", "second", at: 2_000),
            textItem("m3", "third", at: 3_000),
            textItem("m4", "fourth", at: 4_000),
        ]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))
        update(coordinator, bridge)

        #expect(layouts == 2, "the fallback applies the head-only snapshot before the full one")
        #expect(dataSource.snapshot().itemIdentifiers == [.message("m2"), .message("m3"), .message("m4")])
        #expect(
            host.contentOffsetY == 200,
            "the fallback must absorb the trim (-400), not the appended height (+300)"
        )
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(coordinator.anchor.hasUnreadBelow)
    }

    @Test("draining folded leading work with a tail append preserves the reader anchor")
    func leadingWorkShrinkWithTailAppendPreservesReaderOffset() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        let thinking1 = reasoningItem("w1", "first thought", at: 1_000)
        let thinking2 = reasoningItem("w2", "second thought", at: 2_000)
        let answer = textItem("answer", "all done", role: .assistant, at: 3_000)
        snapshot.timeline = [thinking1, thinking2, answer]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge, reasoningVisible: true)
        coordinator.handleLayoutGeometryChanged()
        let dataSource = try #require(coordinator.dataSource)
        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer")])

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // The window cap drains both folded work items (-300 above the
        // reader) while a new tail message arrives (+200). The first message
        // id stays "answer", so only leading-work shrinkage identifies the trim.
        var layouts = 0
        host.onLayoutNow = { host in
            layouts += 1
            if layouts == 1 {
                host.contentHeight -= 300
            } else {
                host.contentHeight += 200
            }
        }
        defer { host.onLayoutNow = nil }
        snapshot.timeline = [answer, textItem("m4", "next", at: 4_000)]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))
        update(coordinator, bridge, reasoningVisible: true)

        #expect(dataSource.snapshot().itemIdentifiers == [.message("answer"), .message("m4")])
        #expect(host.contentOffsetY == 300)
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(coordinator.anchor.hasUnreadBelow, "the new tail row is unread below the reader")
    }

    @Test("hiding a trailing reasoning-only row is not reported as unread content")
    func trailingReasoningRemovalDoesNotMarkUnread() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        snapshot.timeline = [
            textItem("m1", "first", at: 1_000),
            textItem("m2", "last", at: 2_000),
            reasoningItem("tail", "checking", at: 3_000),
        ]
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge, reasoningVisible: true)
        coordinator.handleLayoutGeometryChanged()
        let dataSource = try #require(coordinator.dataSource)
        #expect(
            dataSource.snapshot().itemIdentifiers
                == [.message("m1"), .message("m2"), .message("tail")]
        )

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        host.onLayoutNow = { $0.contentHeight -= 200 }
        defer { host.onLayoutNow = nil }
        update(coordinator, bridge, reasoningVisible: false)

        #expect(dataSource.snapshot().itemIdentifiers == [.message("m1"), .message("m2")])
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(
            !coordinator.anchor.hasUnreadBelow,
            "removing a tail work row is not a bottom append"
        )
    }

    @Test("shrinking live reasoning while text remains does not mark unread below")
    func liveReasoningShrinkIsNotAppend() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        let session = SessionRef(hostId: "host-local", sessionId: "session-idle")
        bridge.apply(
            LiveDelta.textDelta(
                session: session,
                attemptId: "a1",
                blockId: "answer-text",
                chunk: "streaming answer",
                replace: true,
                incomplete: false
            )
        )
        bridge.apply(
            LiveDelta.reasoningDelta(
                session: session,
                attemptId: "a1",
                blockId: "answer-reasoning",
                chunk: "weighing options",
                replace: true,
                incomplete: false
            )
        )
        update(coordinator, bridge)
        coordinator.handleLayoutGeometryChanged()
        let dataSource = try #require(coordinator.dataSource)
        let rowsBefore = dataSource.snapshot().itemIdentifiers

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(!coordinator.anchor.hasUnreadBelow)

        // The reasoning block is cleared while streamed text remains: the live
        // content shrinks. It must not take the contentAppended fast path.
        bridge.apply(
            LiveDelta.reasoningDelta(
                session: session,
                attemptId: "a1",
                blockId: "answer-reasoning",
                chunk: "",
                replace: true,
                incomplete: false
            )
        )
        update(coordinator, bridge)

        #expect(dataSource.snapshot().itemIdentifiers == rowsBefore)
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(!coordinator.anchor.hasUnreadBelow)
    }

    @Test func keyboardOverlapReturnsExactIntersectionAndAvoidsDoubleCounting() {
        let screen = CGRect(x: 0, y: 0, width: 393, height: 852)
        let keyboardVisible = CGRect(x: 0, y: 516, width: 393, height: 336)
        let keyboardHidden = CGRect(x: 0, y: 852, width: 393, height: 336)

        // Full-height collection view extending behind the keyboard gets exact overlap.
        let fullFrame = CGRect(x: 0, y: 0, width: 393, height: 852)
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: fullFrame,
                keyboardEndFrame: keyboardVisible,
                screenBounds: screen
            ) == 336
        )

        // Once SwiftUI shrinks bounds above the keyboard, overlap drops to 0.
        let shrunkFrame = CGRect(x: 0, y: 0, width: 393, height: 516)
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: shrunkFrame,
                keyboardEndFrame: keyboardVisible,
                screenBounds: screen
            ) == 0
        )

        // Off-screen keyboard produces 0 overlap.
        #expect(
            TranscriptUIKitCollectionView.keyboardOverlap(
                collectionFrameInWindow: fullFrame,
                keyboardEndFrame: keyboardHidden,
                screenBounds: screen
            ) == 0
        )

        // Extra keyboard inset subtracts the 34pt home indicator so it is never
        // double-counted alongside `safeAreaInsets.bottom`.
        #expect(
            TranscriptUIKitCollectionView.extraKeyboardInset(
                collectionFrameInWindow: fullFrame,
                keyboardEndFrame: keyboardVisible,
                referenceBounds: screen,
                bottomSafeAreaInset: 34
            ) == 302
        )
        #expect(
            TranscriptUIKitCollectionView.extraKeyboardInset(
                collectionFrameInWindow: fullFrame,
                keyboardEndFrame: keyboardHidden,
                referenceBounds: screen,
                bottomSafeAreaInset: 34
            ) == 0
        )
    }

    @Test("bottom-delta offset shifts readingHistory on keyboard and composer changes with clamping")
    func bottomDeltaOffsetShiftsAndClamps() {
        // Middle of transcript: keyboard rises +295pt -> offset shifts +295pt.
        #expect(
            TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: 500,
                bottomInsetDelta: 295,
                minOffset: -120,
                maxOffset: 2_000
            ) == 795
        )
        // Keyboard dismisses -295pt -> offset shifts back -295pt.
        #expect(
            TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: 795,
                bottomInsetDelta: -295,
                minOffset: -120,
                maxOffset: 2_000
            ) == 500
        )
        // Short conversation clamps to maxOffset (-120) so no top blank space appears.
        #expect(
            TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: -120,
                bottomInsetDelta: 295,
                minOffset: -120,
                maxOffset: -120
            ) == -120
        )
    }

    @Test("composer height delta shifts readingHistory offset in lockstep")
    func composerDeltaShiftsReadingHistory() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        host.adjustedTopInset = 120
        host.adjustedBottomInset = 140
        update(coordinator, bridge)

        host.isUserInteracting = true
        host.contentOffsetY = 600
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // An approval card expands the composer by +120pt.
        host.adjustedBottomInset = 260
        coordinator.handleComposerBottomInsetDelta(120)
        #expect(host.contentOffsetY == 720)
        #expect(coordinator.anchor.state == .readingHistory)

        // Dismissing the approval card shrinks the composer by -120pt.
        host.adjustedBottomInset = 140
        coordinator.handleComposerBottomInsetDelta(-120)
        #expect(host.contentOffsetY == 600)
    }

    @Test("a brief tap (isTracking only) never deadlocks scheduled bottom convergence")
    func tapDoesNotDeadlockScheduledConvergence() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_000
        update(coordinator, bridge)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // Simulate a brief tap (`isUserInteracting == true`, `isDragging == false`,
        // `isDecelerating == false`) while streaming content arrives.
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = false
        host.contentHeight = 2_300
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(host.distanceFromBottom <= 1)

        // A second growth after the tap must still converge.
        host.isUserInteracting = false
        host.isDraggingOverride = nil
        host.contentHeight = 2_600
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(host.distanceFromBottom <= 1)
    }

    @Test("a downward fling that decelerates short of the tail keeps the reader's position when deceleration ends")
    func interruptedDecelerationEndDoesNotSnapToBottom() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 3_000
        update(coordinator, bridge)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.distanceFromBottom <= 1)

        let startingBottom = host.bottomOffsetY
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = startingBottom - 900
        var target = CGPoint(x: 0, y: startingBottom)
        coordinator.scrollViewWillEndDragging(
            collectionView,
            withVelocity: CGPoint(x: 0, y: 2.5),
            targetContentOffset: &target
        )
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // Stream growth lands mid-deceleration: convergence is deferred, not run.
        host.contentOffsetY = startingBottom - 700
        coordinator.scrollViewDidScroll(collectionView)
        host.contentHeight = 3_400
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        let arrestedOffset = host.contentOffsetY
        #expect(abs(arrestedOffset - (startingBottom - 700)) < 0.001)
        #expect(host.distanceFromBottom > 1_000)

        // Deceleration ends (system interruption or a natural stop) 1,100pt
        // above the tail. The reader owns the position; nothing may converge.
        host.isUserInteracting = false
        host.isDraggingOverride = nil
        host.isDecelerating = false
        coordinator.scrollViewDidEndDecelerating(collectionView)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(!coordinator.anchor.isNearBottom)
        #expect(host.contentOffsetY == arrestedOffset)
        #expect(host.distanceFromBottom > 1_000)

        // A later streaming growth must not drag the reader down either.
        host.contentHeight = 3_800
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.contentOffsetY == arrestedOffset)
    }

    @Test("a touch that arrests a downward fling during streaming hands the position to the reader")
    func touchArrestDuringFlingDoesNotSnapOnStreamingGrowth() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 3_000
        update(coordinator, bridge)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        let startingBottom = host.bottomOffsetY
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = startingBottom - 900
        var target = CGPoint(x: 0, y: startingBottom)
        coordinator.scrollViewWillEndDragging(
            collectionView,
            withVelocity: CGPoint(x: 0, y: 2.5),
            targetContentOffset: &target
        )
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // Content arrives while the fling is decelerating: the pending
        // convergence must wait for the interaction to end.
        host.contentOffsetY = startingBottom - 700
        coordinator.scrollViewDidScroll(collectionView)
        host.contentHeight = 3_400
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        // The reader's finger lands and stops the momentum 700pt above the old
        // tail. No scroll sample arrives while the finger holds; the lift is a
        // non-decelerating drag end. The pending convergence must not snap.
        host.isDraggingOverride = true
        host.isDecelerating = false
        let arrestedOffset = host.contentOffsetY
        coordinator.scrollViewWillBeginDragging(collectionView)
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(!coordinator.anchor.isNearBottom)
        host.isUserInteracting = false
        host.isDraggingOverride = nil
        coordinator.scrollViewDidEndDragging(collectionView, willDecelerate: false)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.contentOffsetY == arrestedOffset)
        #expect(host.distanceFromBottom > 1_000)

        // The next streaming growth still leaves the reader where they stopped.
        host.contentHeight = 3_800
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(host.contentOffsetY == arrestedOffset)
        #expect(!coordinator.anchor.isNearBottom)
    }

    @Test("a drag projected toward the tail that ends without deceleration settles to reading history")
    func nonDeceleratingDragEndSettlesInterruptedFling() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 3_000
        update(coordinator, bridge)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .pinnedToBottom)

        let startingBottom = host.bottomOffsetY
        // UIKit projected a tail target for this drag, but the lift reports no
        // deceleration, so the viewport stays where the gesture left it.
        host.isUserInteracting = true
        host.isDraggingOverride = true
        host.contentOffsetY = startingBottom - 700
        var target = CGPoint(x: 0, y: startingBottom)
        coordinator.scrollViewWillEndDragging(
            collectionView,
            withVelocity: CGPoint(x: 0, y: 2.5),
            targetContentOffset: &target
        )
        #expect(coordinator.anchor.state == .pinnedToBottom)

        host.contentHeight = 3_400
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()

        host.isUserInteracting = false
        host.isDraggingOverride = nil
        coordinator.scrollViewDidEndDragging(collectionView, willDecelerate: false)
        await drainMainQueue()
        #expect(coordinator.anchor.state == .readingHistory)
        #expect(!coordinator.anchor.isNearBottom)
        #expect(host.distanceFromBottom > 1_000)
    }

    @Test("gentle upward drag stopping within pinThreshold stays in readingHistory, while downward fling stays pinned during deceleration")
    func dragEndAndDecelerationIntent() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 2_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // Gently drag up 20pt and lift with zero velocity: stays in readingHistory.
        host.isUserInteracting = true
        host.contentOffsetY = host.bottomOffsetY - 20
        _ = anchor.handle(
            .willEndDragging(velocityY: 0, targetOffsetY: host.bottomOffsetY - 20),
            metrics: host.metrics
        )
        #expect(anchor.state == .readingHistory)

        // Fling downward from 500pt above bottom targeting the bottom:
        // intermediate deceleration frames must NOT undo `.pinnedToBottom`.
        host.contentOffsetY = host.bottomOffsetY - 500
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(anchor.state == .pinnedToBottom)

        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 350
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom)
    }

    @Test("an interrupted downward fling above the bottom hands the position to the reader")
    func interruptedFlingAboveBottomStopsFollowing() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // Fling toward the live tail from 900pt above it.
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(anchor.state == .pinnedToBottom)
        host.contentOffsetY = host.bottomOffsetY - 700
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom, "a decelerating frame keeps the pin")

        // The reader arrests the momentum 700pt above the bottom; the fling never
        // reached the tail, so proximity must not re-pin it.
        host.isUserInteracting = false
        host.isDecelerating = false
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)
        #expect(!anchor.isNearBottom, "the jump-to-bottom control must stay available")

        // A later streaming append must not drag the reader down either.
        host.contentHeight = 3_400
        _ = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(anchor.state == .readingHistory)
        #expect(anchor.hasUnreadBelow)
    }

    @Test("a touch that arrests a downward fling above the pin threshold hands the position to the reader")
    func touchArrestDuringDownwardDecelerationHandsPositionToReader() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // Fling toward the live tail from 900pt above it; deceleration is in
        // flight with the anchor pinned so intermediate frames do not release.
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(anchor.state == .pinnedToBottom)

        // The reader's finger lands to arrest the momentum 700pt above the
        // bottom. `willBeginDragging` is the only sample that arrives before
        // the lift, so it must hand the position to the reader right away.
        host.contentOffsetY = host.bottomOffsetY - 700
        host.isDraggingOverride = true
        host.isDecelerating = false
        let arrest = anchor.handle(.willBeginDragging, metrics: host.metrics)
        #expect(arrest == .none)
        #expect(anchor.state == .readingHistory, "arresting the fling must not keep the bottom pin")
        #expect(!anchor.isNearBottom, "the jump-to-bottom control must stay available")

        // Streaming content arrives after the lift: the reader stays put and
        // only the unread marker rises.
        host.isUserInteracting = false
        host.isDraggingOverride = nil
        host.contentHeight = 3_400
        let appended = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(appended == .none)
        #expect(anchor.state == .readingHistory)
        #expect(anchor.hasUnreadBelow)
        #expect(anchor.distanceFromBottom > TranscriptScrollAnchor.pinThreshold)
    }

    @Test("a downward fling that reaches the pin threshold still converges to the bottom")
    func downwardFlingReachingPinThresholdStillConverges() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        #expect(anchor.state == .pinnedToBottom)

        // Momentum carries the viewport to within the pin threshold of the tail.
        host.contentOffsetY = host.bottomOffsetY - 20
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom)

        // Deceleration ends a few points short of the exact bottom; that is a
        // legitimate near-bottom stop, so it converges instead of reading.
        host.isUserInteracting = false
        host.isDraggingOverride = nil
        host.isDecelerating = false
        host.contentOffsetY = host.bottomOffsetY - 12
        let settled = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(settled == .scheduleConverge)
        #expect(anchor.state == .pinnedToBottom)
        #expect(anchor.isNearBottom)
    }

    @Test("the end of deceleration hands an interrupted downward fling to the reader")
    func interactionEndedSettlesInterruptedFling() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        host.contentOffsetY = host.bottomOffsetY - 700
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom)

        host.isUserInteracting = false
        host.isDecelerating = false
        let request = anchor.handle(.interactionEnded, metrics: host.metrics)
        #expect(request == .none)
        #expect(anchor.state == .readingHistory)
        #expect(!anchor.isNearBottom)

        // A later streaming append must not drag the reader down.
        host.contentHeight = 3_400
        #expect(anchor.handle(.contentAppended, metrics: host.metrics) == .none)
        #expect(anchor.state == .readingHistory)
        #expect(anchor.hasUnreadBelow)
    }

    @Test("the end of a near-bottom deceleration still converges while pinned")
    func interactionEndedWithinPinThresholdStillConverges() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.isDecelerating = true
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        host.contentOffsetY = host.bottomOffsetY - 20
        _ = anchor.handle(.didScroll, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom)

        host.isUserInteracting = false
        host.isDecelerating = false
        host.contentOffsetY = host.bottomOffsetY - 12
        let request = anchor.handle(.interactionEnded, metrics: host.metrics)
        #expect(request == .scheduleConverge)
        #expect(anchor.state == .pinnedToBottom)
        #expect(anchor.isNearBottom)
    }

    @Test("a jump started during a fling is not mistaken for an interrupted fling")
    func jumpDuringFlingKeepsJumping() {
        var anchor = TranscriptScrollAnchor()
        let host = FakeTranscriptScrollHost()
        host.viewportHeight = 600
        host.contentHeight = 3_000
        apply(anchor.handle(.rowsReady, metrics: host.metrics), to: host)
        #expect(anchor.state == .pinnedToBottom)

        // A fling toward the tail is still decelerating when the reader taps Send.
        host.isUserInteracting = true
        host.isDraggingOverride = false
        host.contentOffsetY = host.bottomOffsetY - 900
        _ = anchor.handle(
            .willEndDragging(velocityY: 2.5, targetOffsetY: host.bottomOffsetY),
            metrics: host.metrics
        )
        _ = anchor.handle(.jumpRequested, metrics: host.metrics)
        #expect(anchor.state == .jumpingToBottom)

        // The jump cancels the scroll, so its own frames report no interaction.
        host.isUserInteracting = false
        host.contentOffsetY = host.bottomOffsetY - 700
        _ = anchor.handle(.contentAppended, metrics: host.metrics)
        #expect(
            anchor.state == .jumpingToBottom,
            "an in-flight jump owns the position; it must not settle as a reader stop"
        )

        _ = anchor.handle(.animationEnded, metrics: host.metrics)
        #expect(anchor.state == .pinnedToBottom)
    }

    @Test("status bar tap scrolls to top and enters readingHistory; inline layout toggle releases bottom pin")
    func statusBarTapAndInlineToggle() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host)
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        host.contentHeight = 2_400
        update(coordinator, bridge)
        #expect(coordinator.anchor.state == .pinnedToBottom)

        #expect(coordinator.scrollViewShouldScrollToTop(collectionView))
        #expect(coordinator.anchor.state == .readingHistory)

        // Re-pin at bottom, then toggle an inline Markdown block (code/table/details).
        host.isUserInteracting = true
        host.contentOffsetY = host.bottomOffsetY
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .pinnedToBottom)

        coordinator.handleInlineLayoutToggle()
        #expect(coordinator.anchor.state == .readingHistory)
    }

    @Test("visible row anchor skips rows hidden behind the navigation bar top inset")
    func visibleRowAnchorRespectsTopInset() {
        let rowIds: [TranscriptRowID] = [.message("behind-nav"), .message("visible")]
        let frames: [TranscriptRowID: CGRect] = [
            .message("behind-nav"): CGRect(x: 0, y: 0, width: 390, height: 100),
            .message("visible"): CGRect(x: 0, y: 100, width: 390, height: 200),
        ]
        // At offset 0 with 120pt navigation-bar top inset, `behind-nav` (maxY 100)
        // is above the visible top edge (120); `visible` must be selected.
        let selection = TranscriptVisibleRowAnchor.select(
            oldRowIds: rowIds,
            survivingRowIds: Set(rowIds),
            oldOffsetY: 0,
            visibleTopInset: 120,
            frame: { frames[$0] }
        )
        #expect(selection?.rowId == .message("visible"))
    }

    @Test("a transcript that projects no rows still reports initial layout ready")
    func emptyVisibleProjectionStillReportsInitialLayoutReady() async throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        var snapshot = try #require(bridge.conversation)
        // A completed turn whose only content is reasoning. With Reasoning
        // hidden the projection filters every block out, but the timeline is
        // non-empty, so `ConversationView` still renders the transcript and
        // gates the composer on the initial-layout callback.
        snapshot.timeline = [reasoningItem("r-1", "weighing the options", at: 1_000)]
        snapshot.running = false
        snapshot.revision += 1
        bridge.apply(.conversation(snapshot))

        let host = FakeTranscriptScrollHost()
        var ready = false
        let (coordinator, collectionView) = makeCoordinator(bridge: bridge, host: host) {
            ready = true
        }
        defer { withExtendedLifetime(collectionView) {} }
        host.viewportHeight = 844
        update(coordinator, bridge, reasoningVisible: false)
        coordinator.handleLayoutGeometryChanged()
        await drainMainQueue()

        let dataSource = try #require(coordinator.dataSource)
        #expect(dataSource.snapshot().itemIdentifiers.isEmpty)
        #expect(
            ready,
            "the composer gate must open even when the visible projection has no rows"
        )
    }
}

// MARK: - Completion fences

/// The coordinator's older-history prefetch flag and keyboard animation flag
/// share one fence shape. These tests pin the ownership rules it relies on
/// without depending on UIKit animation timing.
@Suite("Transcript completion fence")
struct TranscriptCompletionFenceTests {
    @Test("a completion that lost ownership cannot release a newer owner's flag")
    func staleCompletionCannotReleaseNewerOwner() {
        var fence = TranscriptCompletionFence()
        var isFlagged = false

        // A first owner starts (an older-history prefetch or a keyboard
        // animation), then a newer owner takes the same flag before the first
        // completion runs.
        let stale = fence.begin()
        isFlagged = true
        let current = fence.begin()
        isFlagged = true

        // The interrupted completion arrives late: it must not clear the newer
        // owner's flag, which would re-enable suppressed layout paths while the
        // replacement animation is still running.
        if fence.isCurrent(stale) { isFlagged = false }
        #expect(!fence.isCurrent(stale))
        #expect(isFlagged)

        // The newest completion owns the final state.
        if fence.isCurrent(current) { isFlagged = false }
        #expect(!isFlagged)
    }

    @Test("a session reset drops the previous session's completion")
    func sessionResetInvalidatesInFlightCompletion() {
        var fence = TranscriptCompletionFence()
        var isPrefetching = false

        let previousSession = fence.begin()
        isPrefetching = true

        // Session switch: reset releases the flag for the new session and
        // invalidates the old request, so its completion can neither clear a
        // flag the new session re-took nor strand the new session.
        fence.invalidate()
        isPrefetching = false

        let newSession = fence.begin()
        isPrefetching = true

        if fence.isCurrent(previousSession) { isPrefetching = false }
        #expect(isPrefetching, "the previous session's completion is stale")
        if fence.isCurrent(newSession) { isPrefetching = false }
        #expect(!isPrefetching)
    }

    @Test("a non-animated update releases the flag itself instead of stranding it")
    func nonAnimatedUpdateReleasesFlag() {
        var fence = TranscriptCompletionFence()
        var isAnimating = false

        let animated = fence.begin()
        isAnimating = true

        // A zero-duration keyboard change supersedes the animation: it drops the
        // pending token and clears the flag itself. Leaving the flag to the
        // now-stale completion would strand it set forever.
        fence.invalidate()
        isAnimating = false
        #expect(!fence.isCurrent(animated))
        #expect(!isAnimating)

        // The next animation still owns the final state.
        let next = fence.begin()
        #expect(fence.isCurrent(next))
        isAnimating = true
        if fence.isCurrent(next) { isAnimating = false }
        #expect(!isAnimating)
    }

    @Test("geometry sampler reports exact visibleBottomDelta on viewport and bottom-inset changes")
    func geometrySamplerComputesVisibleBottomDelta() {
        var sampler = TranscriptGeometrySampler()
        // Initial 0 -> non-zero layout reports 0 visibleBottomDelta.
        let initial = sampler.consumeChange(
            viewportHeight: 852,
            contentHeight: 2_000,
            adjustedTopInset: 100,
            adjustedBottomInset: 112
        )
        #expect(initial == TranscriptGeometryChange(visibleBottomDelta: 0))

        // Viewport shrinks by 300pt (SwiftUI keyboard shrink) -> +300 visibleBottomDelta.
        let shrunk = sampler.consumeChange(
            viewportHeight: 552,
            contentHeight: 2_000,
            adjustedTopInset: 100,
            adjustedBottomInset: 112
        )
        #expect(shrunk == TranscriptGeometryChange(visibleBottomDelta: 300))

        // Viewport restores by 300pt -> -300 visibleBottomDelta.
        let restored = sampler.consumeChange(
            viewportHeight: 852,
            contentHeight: 2_000,
            adjustedTopInset: 100,
            adjustedBottomInset: 112
        )
        #expect(restored == TranscriptGeometryChange(visibleBottomDelta: -300))

        // Bottom inset grows by 280pt -> +280 visibleBottomDelta.
        let insetGrown = sampler.consumeChange(
            viewportHeight: 852,
            contentHeight: 2_000,
            adjustedTopInset: 100,
            adjustedBottomInset: 392
        )
        #expect(insetGrown == TranscriptGeometryChange(visibleBottomDelta: 280))
    }

    @Test("performWithoutLayoutGeometryNotification syncs sampler without firing re-entrant hook")
    @MainActor
    func suppressedGeometryNotificationKeepsSamplerSynced() {
        let layout = TranscriptCollectionLayout.makeListLayout()
        let collectionView = TranscriptUIKitCollectionView(
            frame: CGRect(x: 0, y: 0, width: 390, height: 844),
            collectionViewLayout: layout
        )
        var changes = 0
        collectionView.onLayoutGeometryChanged = { _, _ in changes += 1 }
        collectionView.sampleLayoutGeometry()
        let baseline = changes

        collectionView.performWithoutLayoutGeometryNotification {
            _ = collectionView.applyBottomContentInset(120, notify: false)
            collectionView.adjustedContentInsetDidChange()
        }
        #expect(changes == baseline)

        // A follow-up sample sees no unconsumed delta.
        collectionView.sampleLayoutGeometry()
        #expect(changes == baseline)
    }

    @Test("pendingKeyboardBottomInsetDelta previews delta without mutating contentInset")
    @MainActor
    func pendingKeyboardDeltaDoesNotMutateInset() {
        let layout = TranscriptCollectionLayout.makeListLayout()
        let collectionView = TranscriptUIKitCollectionView(
            frame: CGRect(x: 0, y: 0, width: 390, height: 844),
            collectionViewLayout: layout
        )
        _ = collectionView.applyBottomContentInset(80, notify: false)
        let beforeInset = collectionView.contentInset.bottom

        let keyboard = CGRect(x: 0, y: 544, width: 390, height: 300)
        let screen = CGRect(x: 0, y: 0, width: 390, height: 844)
        let delta = collectionView.pendingKeyboardBottomInsetDelta(keyboard, referenceBounds: screen)
        #expect(delta == 300)
        #expect(collectionView.contentInset.bottom == beforeInset)
    }

    @Test("readingHistory shifts on visibleBottomDelta and uses preChangeOffsetY to avoid double-shift")
    @MainActor
    func readingHistoryShiftsOnVisibleBottomDeltaWithoutDoubleShift() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let binding = BindingBox(isNearBottom: true, hasUnreadBelow: false)
        let layout = TranscriptCollectionLayout.makeListLayout()
        let collectionView = TranscriptUIKitCollectionView(frame: .zero, collectionViewLayout: layout)
        let coordinator = TranscriptCollectionView.Coordinator(
            bridge: bridge,
            hostId: "host-a",
            sessionId: "session-a",
            isNearBottom: Binding(get: { binding.isNearBottom }, set: { binding.isNearBottom = $0 }),
            hasUnreadBelow: Binding(get: { binding.hasUnreadBelow }, set: { binding.hasUnreadBelow = $0 })
        )
        coordinator.configure(collectionView: collectionView, scrollHost: host)
        defer { withExtendedLifetime(collectionView) {} }

        host.viewportHeight = 844
        host.contentHeight = 2_400
        host.adjustedTopInset = 100
        host.adjustedBottomInset = 100
        coordinator.update(
            bridge: bridge,
            reasoningVisible: false,
            hostId: "host-a",
            sessionId: "session-a",
            scrollToBottomTrigger: 0
        )
        // Enter readingHistory at offset 800.
        host.isUserInteracting = true
        host.contentOffsetY = 800
        coordinator.scrollViewDidScroll(collectionView)
        host.isUserInteracting = false
        #expect(coordinator.anchor.state == .readingHistory)

        // Keyboard opens via viewport shrink (+300): shifts offset 800 -> 1100.
        host.viewportHeight = 544
        coordinator.handleLayoutGeometryChanged(visibleBottomDelta: 300, preChangeOffsetY: 800)
        #expect(host.contentOffsetY == 1_100)

        // Near bottom (offset 1900, max 1956), keyboard closes (-300):
        // simulate UIKit clamping contentOffsetY down to 1656 before our hook runs.
        host.contentOffsetY = 1_656
        host.viewportHeight = 844
        coordinator.handleLayoutGeometryChanged(visibleBottomDelta: -300, preChangeOffsetY: 1_900)
        // Must shift once from preChangeOffsetY (1900 - 300 = 1600), not from 1656 (1356).
        #expect(host.contentOffsetY == 1_600)
    }

    @Test("status bar tap on a short conversation already at top keeps pinnedToBottom")
    @MainActor
    func statusBarTapAtTopKeepsPinnedToBottom() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let host = FakeTranscriptScrollHost()
        let binding = BindingBox(isNearBottom: true, hasUnreadBelow: false)
        let layout = TranscriptCollectionLayout.makeListLayout()
        let collectionView = TranscriptUIKitCollectionView(frame: .zero, collectionViewLayout: layout)
        let coordinator = TranscriptCollectionView.Coordinator(
            bridge: bridge,
            hostId: "host-a",
            sessionId: "session-a",
            isNearBottom: Binding(get: { binding.isNearBottom }, set: { binding.isNearBottom = $0 }),
            hasUnreadBelow: Binding(get: { binding.hasUnreadBelow }, set: { binding.hasUnreadBelow = $0 })
        )
        coordinator.configure(collectionView: collectionView, scrollHost: host)
        defer { withExtendedLifetime(collectionView) {} }

        host.viewportHeight = 844
        host.contentHeight = 300
        host.adjustedTopInset = 100
        host.adjustedBottomInset = 100
        coordinator.update(
            bridge: bridge,
            reasoningVisible: false,
            hostId: "host-a",
            sessionId: "session-a",
            scrollToBottomTrigger: 0
        )
        #expect(coordinator.anchor.state == .pinnedToBottom)
        #expect(host.contentOffsetY == -100)

        #expect(coordinator.scrollViewShouldScrollToTop(collectionView))
        #expect(coordinator.anchor.state == .pinnedToBottom)
    }

    @Test("transcript background tap forwards onDismissKeyboard unless cancelled by inline toggle")
    @MainActor
    func transcriptBackgroundTapDismissesKeyboard() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        let binding = BindingBox(isNearBottom: true, hasUnreadBelow: false)
        var dismissCount = 0
        let coordinator = TranscriptCollectionView.Coordinator(
            bridge: bridge,
            hostId: "host-a",
            sessionId: "session-a",
            isNearBottom: Binding(get: { binding.isNearBottom }, set: { binding.isNearBottom = $0 }),
            hasUnreadBelow: Binding(get: { binding.hasUnreadBelow }, set: { binding.hasUnreadBelow = $0 }),
            onDismissKeyboard: { dismissCount += 1 }
        )
        coordinator.handleTranscriptBackgroundTap()
        RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        #expect(dismissCount == 1)

        // An inline toggle in the same touch cycle cancels background dismissal.
        coordinator.handleTranscriptBackgroundTap()
        coordinator.handleInlineLayoutToggle()
        RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        #expect(dismissCount == 1)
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
