// Explicit transcript scroll anchor: one mutually exclusive intent, one
// transition table, and the bottom-convergence primitives.
//
// The transcript previously tracked scroll intent with several interacting
// booleans (`didInitialScrollToBottom`, `isPinnedToBottom`, `pendingBottomPin`,
// and the `lastShowsWorking || lastIsRunning` gate around content growth). That
// combination is why idle sessions stopped re-pinning to the bottom while
// self-sizing rows expanded, and why Jump-to-Bottom flickered the control on
// the first frame of its own animation.
//
// This module replaces the flags with a single four-state machine plus a
// narrow host seam. The machine is pure value logic, so every transition is
// unit-testable; the convergence primitives only talk to `TranscriptScrollHost`,
// which `TranscriptUIKitCollectionView` implements in production and a fake
// implements in tests.

import CoreGraphics
import Foundation
import QuartzCore
import UIKit

/// Mutually exclusive scroll intent of the transcript viewport.
enum TranscriptAnchorState: Equatable {
    /// Waiting for a first valid viewport (`viewport height > 0`) and rows.
    case awaitingInitialLayout
    /// Glued to the bottom. Any bounds, inset, content-size, append or live
    /// growth converges back to the bottom, for idle and running sessions alike.
    case pinnedToBottom
    /// Programmatic animated jump-to-bottom in flight. Transient
    /// `nearBottom == false` frames are suppressed until the animation ends.
    case jumpingToBottom
    /// Reader-controlled position. Never scrolls on its own; new tail content
    /// only raises the unread marker.
    case readingHistory
}

/// One geometry sample of the transcript viewport.
struct TranscriptScrollMetrics: Equatable {
    var viewportHeight: CGFloat = 0
    var contentHeight: CGFloat = 0
    var adjustedTopInset: CGFloat = 0
    var adjustedBottomInset: CGFloat = 0
    var contentOffsetY: CGFloat = 0
    /// The reader is dragging, tracking or decelerating.
    var isUserInteracting: Bool = false
    /// Whether the reader's finger is actively dragging (`UIScrollView.isDragging`).
    /// When `nil` (tests that only set `isUserInteracting`), falls back to
    /// `isUserInteracting`.
    var isDragging: Bool? = nil
    /// The projection has at least one row, so bottom anchoring is meaningful.
    var hasRows: Bool = false

    static let empty = TranscriptScrollMetrics()

    var effectiveIsDragging: Bool { isDragging ?? isUserInteracting }

    var isViewportValid: Bool { viewportHeight > 0 }

    /// Distance from the visible bottom edge to the end of the content.
    ///
    /// Only `adjustedContentInset.bottom` participates: UIKit folds the
    /// composer safe-area inset, the home indicator and any explicit content
    /// inset into it, so the transcript never re-derives the composer height.
    var distanceFromBottom: CGFloat {
        max(0, contentHeight + adjustedBottomInset - (contentOffsetY + viewportHeight))
    }

    /// Content offset that shows the end of the content.
    var bottomOffsetY: CGFloat {
        max(-adjustedTopInset, contentHeight - viewportHeight + adjustedBottomInset)
    }
}

/// Inputs that can move the transcript anchor.
enum TranscriptAnchorEvent: Equatable {
    /// Session reset: forget all scroll intent and wait for the next layout.
    case reset
    /// Rows were projected into the data source (initial render or update).
    case rowsReady
    /// `bounds.size`, `contentSize.height` or `adjustedContentInset` changed.
    case layoutGeometryChanged
    /// Tail row added, working row toggled, or live content grew.
    case contentAppended
    /// Jump-to-Bottom from the control, a send, or a status-bar tap.
    case jumpRequested
    /// Reader tapped to expand or collapse an inline work/tool disclosure.
    case readerToggledExpansion
    /// Reader tapped the status bar to scroll to the top.
    case scrolledToTop
    /// Re-sample distance and near-bottom reports without altering scroll intent.
    case refreshReports
    case animationEnded
    case willBeginDragging
    case didScroll
    case willEndDragging(velocityY: CGFloat, targetOffsetY: CGFloat)
    /// UIKit reported the end of a drag or deceleration. No final
    /// non-interacting `didScroll` is guaranteed, so this is where an
    /// interrupted downward fling is settled.
    case interactionEnded
}

/// What the coordinator must do to the scroll view for one anchor event.
enum TranscriptAnchorScrollRequest: Equatable {
    case none
    /// Anchor to the bottom synchronously (same runloop, no animation).
    case convergeImmediately
    /// Anchor to the bottom on the next runloop, coalescing streaming updates.
    case scheduleConverge
    /// Animate to the bottom, then reconcile on
    /// `scrollViewDidEndScrollingAnimation`.
    case animateToBottom
    /// Cancel an in-flight programmatic scroll so the gesture owns the position.
    case cancelProgrammaticScroll
}

/// The transcript scroll anchor state machine.
///
/// Every event has exactly one transition per state; see the transition table
/// in the design notes. Invariants enforced here:
/// - no session-shape gate: `pinnedToBottom` converges on geometry changes for
///   idle and running sessions alike;
/// - `jumpingToBottom` never reports `nearBottom == false`, so the control does
///   not flicker on the first animation frame;
/// - only reader interaction can leave the bottom, and only proximity can
///   return to it.
struct TranscriptScrollAnchor: Equatable {
    /// A reader within this distance of the bottom is "at the bottom".
    static let pinThreshold: CGFloat = 40
    /// A reader within this distance of the bottom still sees the control as
    /// near-bottom (the control appears below the threshold).
    static let nearBottomThreshold: CGFloat = 100
    /// Below this distance the transcript already sits at the bottom.
    static let convergedThreshold: CGFloat = 0.5
    /// Post-animation reconciliation distance.
    static let reconcileThreshold: CGFloat = 1

    private(set) var state: TranscriptAnchorState = .awaitingInitialLayout
    private(set) var isNearBottom = true
    private(set) var hasUnreadBelow = false
    private(set) var distanceFromBottom: CGFloat = 0
    /// True after a downward fling whose projected target is at the bottom,
    /// so intermediate deceleration frames do not immediately undo the pin.
    private var deceleratingToBottom = false

    /// Applies one event and returns the scroll action the coordinator must take.
    mutating func handle(
        _ event: TranscriptAnchorEvent,
        metrics: TranscriptScrollMetrics
    ) -> TranscriptAnchorScrollRequest {
        distanceFromBottom = metrics.distanceFromBottom
        switch event {
        case .reset:
            state = .awaitingInitialLayout
            isNearBottom = true
            hasUnreadBelow = false
            deceleratingToBottom = false
            return .none

        case .rowsReady:
            if settleInterruptedFling(metrics) { return .none }
            switch state {
            case .awaitingInitialLayout:
                return anchorInitialLayoutIfReady(metrics)
            case .pinnedToBottom:
                // In-place growth (a reconfigured row, an expanding block) can
                // arrive without a tail-id change. A dropped convergence here
                // would strand the transcript above the bottom until the next
                // gesture, so a ready update re-pins just like a geometry change.
                guard !metrics.effectiveIsDragging else {
                    refreshReports(metrics)
                    return .none
                }
                return .convergeImmediately
            case .jumpingToBottom:
                return .none
            case .readingHistory:
                // A reflowed row can change the reported distance without a
                // tail id change; refresh the near-bottom report so the
                // control reflects where the reader actually is.
                refreshReports(metrics)
                return .none
            }

        case .layoutGeometryChanged:
            // Geometry changes while the reader owns the position must never
            // move it; the same is true mid-jump, where the animation owns it.
            guard !metrics.effectiveIsDragging else {
                refreshReports(metrics)
                return .none
            }
            if settleInterruptedFling(metrics) { return .none }
            switch state {
            case .awaitingInitialLayout:
                return anchorInitialLayoutIfReady(metrics)
            case .pinnedToBottom:
                isNearBottom = true
                return .convergeImmediately
            case .jumpingToBottom:
                // Safety net for an animation that already landed (or never
                // started): once the viewport is at the bottom again the jump
                // is done, and staying mid-jump would ignore every later event.
                if metrics.distanceFromBottom <= Self.convergedThreshold {
                    state = .pinnedToBottom
                    isNearBottom = true
                    hasUnreadBelow = false
                }
                return .none
            case .readingHistory:
                refreshReports(metrics)
                return .none
            }

        case .contentAppended:
            if settleInterruptedFling(metrics) { return .none }
            switch state {
            case .awaitingInitialLayout:
                return anchorInitialLayoutIfReady(metrics)
            case .pinnedToBottom:
                return .scheduleConverge
            case .jumpingToBottom:
                return .none
            case .readingHistory:
                hasUnreadBelow = true
                refreshReports(metrics)
                return .none
            }

        case .jumpRequested:
            // A programmatic jump owns the position; a fling that was still
            // decelerating must not later be mistaken for an interrupted one
            // when the animation's own frames arrive.
            deceleratingToBottom = false
            isNearBottom = true
            hasUnreadBelow = false
            switch state {
            case .awaitingInitialLayout:
                return anchorInitialLayoutIfReady(metrics)
            case .pinnedToBottom:
                guard metrics.distanceFromBottom > Self.convergedThreshold else { return .none }
                state = .jumpingToBottom
                return .animateToBottom
            case .jumpingToBottom, .readingHistory:
                // An animation that starts at the bottom would never fire its
                // completion callback, leaving the anchor stuck mid-jump; settle
                // it instead.
                guard metrics.distanceFromBottom > Self.convergedThreshold else {
                    state = .pinnedToBottom
                    return .none
                }
                state = .jumpingToBottom
                return .animateToBottom
            }

        case .readerToggledExpansion:
            deceleratingToBottom = false
            switch state {
            case .awaitingInitialLayout:
                return .none
            case .jumpingToBottom:
                state = .readingHistory
                refreshReports(metrics)
                return .cancelProgrammaticScroll
            case .pinnedToBottom, .readingHistory:
                state = .readingHistory
                refreshReports(metrics)
                return .none
            }

        case .scrolledToTop:
            deceleratingToBottom = false
            switch state {
            case .awaitingInitialLayout:
                return .none
            case .jumpingToBottom:
                state = .readingHistory
                refreshReports(metrics)
                return .cancelProgrammaticScroll
            case .pinnedToBottom, .readingHistory:
                state = .readingHistory
                refreshReports(metrics)
                return .none
            }

        case .refreshReports:
            refreshReports(metrics)
            return .none

        case .animationEnded:
            deceleratingToBottom = false
            guard state == .jumpingToBottom else { return .none }
            state = .pinnedToBottom
            isNearBottom = true
            hasUnreadBelow = false
            return metrics.distanceFromBottom > Self.reconcileThreshold ? .convergeImmediately : .none

        case .willBeginDragging:
            // A finger landing on a transcript that is decelerating toward the
            // tail arrests that momentum. When the reader is still above the
            // pin threshold, the fling never reached the bottom: hand the
            // position to the reader now. Otherwise the cleared deceleration
            // latch would let the next append or geometry change slide the
            // viewport the rest of the way down and hide the jump control.
            let arrestedDownwardFling = deceleratingToBottom
                && state == .pinnedToBottom
                && metrics.distanceFromBottom > Self.pinThreshold
            deceleratingToBottom = false
            if arrestedDownwardFling {
                state = .readingHistory
                refreshReports(metrics)
                return .none
            }
            // A gesture outranks an in-flight programmatic scroll. The anchor
            // stays in `jumpingToBottom` until the next scroll sample decides
            // between pinned and reading, so the drag is never fought.
            return state == .jumpingToBottom ? .cancelProgrammaticScroll : .none

        case .interactionEnded:
            // `scrollViewDidEndDecelerating` and
            // `scrollViewDidEndDragging(willDecelerate: false)` can be the only
            // callbacks after momentum stops short of the tail. Settle the
            // interrupted fling before any deferred convergence runs.
            guard !metrics.isUserInteracting else {
                refreshReports(metrics)
                return .none
            }
            if settleInterruptedFling(metrics) { return .none }
            deceleratingToBottom = false
            guard state == .pinnedToBottom else {
                refreshReports(metrics)
                return .none
            }
            // A fling that did reach the pin threshold keeps the bottom pin and
            // converges the remaining few points instead of stranding.
            isNearBottom = true
            if metrics.distanceFromBottom > Self.convergedThreshold {
                return .scheduleConverge
            }
            hasUnreadBelow = false
            return .none

        case .didScroll:
            if metrics.isUserInteracting {
                switch state {
                case .awaitingInitialLayout:
                    break
                case .pinnedToBottom:
                    if deceleratingToBottom && !metrics.effectiveIsDragging {
                        if metrics.distanceFromBottom <= Self.pinThreshold {
                            deceleratingToBottom = false
                        }
                    } else if metrics.distanceFromBottom > Self.pinThreshold {
                        state = .readingHistory
                        deceleratingToBottom = false
                    }
                case .jumpingToBottom:
                    state = metrics.distanceFromBottom <= Self.pinThreshold
                        ? .pinnedToBottom
                        : .readingHistory
                case .readingHistory:
                    if metrics.distanceFromBottom <= Self.pinThreshold {
                        state = .pinnedToBottom
                    }
                }
            } else {
                if settleInterruptedFling(metrics) { return .none }
                deceleratingToBottom = false
                if state == .pinnedToBottom {
                    // Strict pinned invariant: a non-user scroll event must never
                    // mark the viewport as away from the bottom; converge instead.
                    isNearBottom = true
                    if metrics.distanceFromBottom > Self.convergedThreshold {
                        return .scheduleConverge
                    }
                    hasUnreadBelow = false
                    return .none
                }
            }
            refreshReports(metrics)
            return .none

        case let .willEndDragging(velocityY, targetOffsetY):
            guard state != .awaitingInitialLayout else { return .none }
            let targetDistance = max(
                0,
                metrics.contentHeight
                    + metrics.adjustedBottomInset
                    - (targetOffsetY + metrics.viewportHeight)
            )
            if velocityY > 0 && targetDistance <= Self.pinThreshold {
                state = .pinnedToBottom
                deceleratingToBottom = metrics.distanceFromBottom > Self.pinThreshold
            } else if velocityY == 0 && targetDistance <= Self.convergedThreshold {
                state = .pinnedToBottom
                deceleratingToBottom = false
            } else {
                state = .readingHistory
                deceleratingToBottom = false
            }
            refreshReports(metrics)
            return .none
        }
    }

    /// First valid layout with rows: anchor to the bottom immediately.
    private mutating func anchorInitialLayoutIfReady(
        _ metrics: TranscriptScrollMetrics
    ) -> TranscriptAnchorScrollRequest {
        guard state == .awaitingInitialLayout, metrics.isViewportValid, metrics.hasRows else {
            refreshReports(metrics)
            return .none
        }
        state = .pinnedToBottom
        isNearBottom = true
        hasUnreadBelow = false
        return .convergeImmediately
    }

    /// Hand an interrupted downward fling to the reader.
    ///
    /// A fling that targeted the bottom pins the anchor while it decelerates so
    /// intermediate frames are not mistaken for the reader leaving. When the
    /// interaction ends above the pin threshold — the reader arrested the
    /// momentum, the system interrupted it, or deceleration simply stopped
    /// short — the position is the reader's now. Treating it as a pinned
    /// geometry change would slide the rest of the way to the bottom and hide the
    /// jump-to-bottom control while the reader is hundreds of points away.
    private mutating func settleInterruptedFling(_ metrics: TranscriptScrollMetrics) -> Bool {
        guard deceleratingToBottom, !metrics.isUserInteracting, state != .jumpingToBottom else {
            return false
        }
        deceleratingToBottom = false
        guard metrics.distanceFromBottom > Self.pinThreshold else { return false }
        state = .readingHistory
        refreshReports(metrics)
        return true
    }

    private mutating func refreshReports(_ metrics: TranscriptScrollMetrics) {
        switch state {
        case .awaitingInitialLayout, .jumpingToBottom:
            isNearBottom = true
        case .pinnedToBottom, .readingHistory:
            isNearBottom = metrics.distanceFromBottom <= Self.nearBottomThreshold
        }
        if metrics.distanceFromBottom <= Self.pinThreshold {
            hasUnreadBelow = false
        }
    }
}

/// Delta reported by `TranscriptGeometrySampler` when viewport geometry changes.
struct TranscriptGeometryChange: Equatable {
    /// Net shift of the visible bottom edge in content coordinates: positive
    /// when the visible area shrinks from the bottom (keyboard/composer rises),
    /// negative when it expands (keyboard/composer dismisses). Zero on initial
    /// `0 -> non-zero` viewport layout.
    let visibleBottomDelta: CGFloat
}

/// Detects changes in the three geometry signals the transcript must react to.
///
/// `contentSize.height` is compared against `nil` on the first sample and
/// against the previous value afterwards, so a `0 -> non-zero` transition is
/// reported. The old collection view gated that transition on
/// `lastContentHeight > 0`, which is exactly why the first self-sizing pass of
/// an idle session never re-pinned to the bottom.
struct TranscriptGeometrySampler: Equatable {
    private var lastViewportHeight: CGFloat?
    private var lastContentHeight: CGFloat?
    private var lastAdjustedTopInset: CGFloat?
    private var lastAdjustedBottomInset: CGFloat?

    /// Returns true when any geometry signal changed since the previous sample.
    mutating func consume(
        viewportHeight: CGFloat,
        contentHeight: CGFloat,
        adjustedTopInset: CGFloat,
        adjustedBottomInset: CGFloat
    ) -> Bool {
        consumeChange(
            viewportHeight: viewportHeight,
            contentHeight: contentHeight,
            adjustedTopInset: adjustedTopInset,
            adjustedBottomInset: adjustedBottomInset
        ) != nil
    }

    /// Returns the geometry change when any signal changed since the previous
    /// sample, or `nil` when all four signals are unchanged.
    mutating func consumeChange(
        viewportHeight: CGFloat,
        contentHeight: CGFloat,
        adjustedTopInset: CGFloat,
        adjustedBottomInset: CGFloat
    ) -> TranscriptGeometryChange? {
        let changed = lastViewportHeight != viewportHeight
            || lastContentHeight != contentHeight
            || lastAdjustedTopInset != adjustedTopInset
            || lastAdjustedBottomInset != adjustedBottomInset
        let visibleBottomDelta: CGFloat
        if let prevViewport = lastViewportHeight,
           let prevBottom = lastAdjustedBottomInset,
           prevViewport > 0,
           viewportHeight > 0 {
            visibleBottomDelta = (prevViewport - viewportHeight)
                + (adjustedBottomInset - prevBottom)
        } else {
            visibleBottomDelta = 0
        }
        lastViewportHeight = viewportHeight
        lastContentHeight = contentHeight
        lastAdjustedTopInset = adjustedTopInset
        lastAdjustedBottomInset = adjustedBottomInset
        return changed ? TranscriptGeometryChange(visibleBottomDelta: visibleBottomDelta) : nil
    }

    /// Advances only the recorded bottom inset so an explicit bottom-inset
    /// transaction does not swallow concurrent viewport or content-size deltas.
    mutating func syncAdjustedBottomInset(_ adjustedBottomInset: CGFloat) {
        lastAdjustedBottomInset = adjustedBottomInset
    }
}

/// The scroll-view surface the anchor needs.
///
/// Production implementation: `TranscriptUIKitCollectionView`. Tests inject a
/// fake so the convergence primitives and the coordinator wiring can be
/// exercised without a rendered cell hierarchy.
@MainActor
protocol TranscriptScrollHost: AnyObject {
    var viewportHeight: CGFloat { get }
    var contentHeight: CGFloat { get }
    var adjustedTopInset: CGFloat { get }
    var adjustedBottomInset: CGFloat { get }
    var contentOffsetY: CGFloat { get }
    /// Dragging, tracking or decelerating.
    var isUserInteracting: Bool { get }
    /// Actively dragging with a finger on screen.
    var isDragging: Bool { get }
    var isDecelerating: Bool { get }
    func layoutNow()
    func scrollToRowBottom(_ index: Int, animated: Bool)
    func setOffsetY(_ y: CGFloat, animated: Bool)
    func stopScrolling()
}

/// The single bottom-convergence primitive pair.
@MainActor
enum TranscriptBottomConvergence {
    /// Synchronous bottom anchor: lay out, align the last row's bottom, then
    /// force the exact bottom offset without implicit CoreAnimation or UIView
    /// animations. Runs up to 3 bounded passes so self-sizing `UIHostingConfiguration`
    /// cells near the bottom measure and settle in the same frame instead of
    /// landing mid-list and jumping on a later KVO pass. Always invoked outside
    /// `layoutSubviews` and `dataSource.apply`.
    static func convergeImmediately(host: TranscriptScrollHost, lastRowIndex: Int?) {
        UIView.performWithoutAnimation {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            defer { CATransaction.commit() }
            host.layoutNow()
            for _ in 0..<3 {
                let previousBottom = host.bottomOffsetY
                if let lastRowIndex {
                    host.scrollToRowBottom(lastRowIndex, animated: false)
                    host.layoutNow()
                }
                host.setOffsetY(host.bottomOffsetY, animated: false)
                host.layoutNow()
                if abs(host.bottomOffsetY - previousBottom) <= TranscriptScrollAnchor.convergedThreshold,
                   host.distanceFromBottom <= TranscriptScrollAnchor.convergedThreshold {
                    break
                }
            }
        }
    }

    /// Animated bottom anchor. Momentum is stopped first, an already converged
    /// viewport needs no animation, otherwise the bottom offset is animated;
    /// `scrollViewDidEndScrollingAnimation` reconciles the estimate.
    ///
    /// The animation deliberately targets the offset instead of calling
    /// `scrollToItem(animated: true)`. `scrollToItem` starts no animation when
    /// the last row already sits inside the visible tail — for example when the
    /// remaining distance comes from `adjustedContentInset.bottom`, or the last
    /// row is taller than the viewport. `scrollViewDidEndScrollingAnimation`
    /// would then never arrive and the anchor would stay in `jumpingToBottom`,
    /// ignoring every later geometry or append event until the reader drags.
    /// A target more than `convergedThreshold` away always animates and always
    /// reports completion, and the completion handler re-aligns the last row.
    /// Returns `true` when an animated scroll was started and UIKit will report
    /// `scrollViewDidEndScrollingAnimation`, or `false` when no animation ran
    /// (already converged or empty), so the caller can settle the anchor
    /// immediately instead of waiting for a callback that will never arrive.
    @discardableResult
    static func animateToBottom(host: TranscriptScrollHost, lastRowIndex: Int?) -> Bool {
        if host.isDecelerating {
            host.stopScrolling()
        }
        guard lastRowIndex != nil,
              host.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold
        else { return false }
        host.layoutNow()
        guard host.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold else { return false }
        host.setOffsetY(host.bottomOffsetY, animated: true)
        return true
    }
}

/// Clamped offset shift for bottom inset changes (keyboard or composer resize)
/// while the reader is browsing history (`readingHistory`).
enum TranscriptBottomDeltaOffset {
    static func targetOffset(
        oldOffsetY: CGFloat,
        bottomInsetDelta: CGFloat,
        minOffset: CGFloat,
        maxOffset: CGFloat
    ) -> CGFloat {
        min(maxOffset, max(minOffset, oldOffsetY + bottomInsetDelta))
    }
}

/// Offset choice for a snapshot that changed the rows above the reader while
/// keeping a row that was already on screen.
enum TranscriptOffsetPreservation {
    /// Keeps the anchor row at its previous viewport position when both
    /// per-row heights are available; otherwise falls back to the total content
    /// delta (or `fallbackDelta` when the caller can isolate the head-trim
    /// part). The result is clamped to the scrollable range.
    static func offset(
        oldOffset: CGFloat,
        contentDelta: CGFloat,
        anchorInViewport: CGFloat?,
        newAnchorMinY: CGFloat?,
        minOffset: CGFloat,
        maxOffset: CGFloat,
        fallbackDelta: CGFloat? = nil
    ) -> CGFloat {
        let candidate: CGFloat
        if let anchorInViewport, let newAnchorMinY {
            candidate = newAnchorMinY - anchorInViewport
        } else {
            candidate = oldOffset + (fallbackDelta ?? contentDelta)
        }
        return min(maxOffset, max(minOffset, candidate))
    }
}

/// Chooses the first surviving row that was visible at the old offset.
///
/// Both reader-anchor preservation and head-trim anchoring use this selector so
/// they never anchor an offscreen row: an offscreen row can lack layout
/// attributes, which forces the content-delta fallback even when the tail also
/// grew. A row is visible when its frame extends below the old offset.
enum TranscriptVisibleRowAnchor {
    struct Selection: Equatable {
        let rowId: TranscriptRowID
        /// The row's `minY` relative to the old viewport top.
        let inViewport: CGFloat?
    }

    static func select(
        oldRowIds: [TranscriptRowID],
        survivingRowIds: Set<TranscriptRowID>,
        oldOffsetY: CGFloat,
        visibleTopInset: CGFloat = 0,
        frame: (TranscriptRowID) -> CGRect?
    ) -> Selection? {
        let visibleTop = oldOffsetY + visibleTopInset
        for rowId in oldRowIds where survivingRowIds.contains(rowId) {
            guard let frame = frame(rowId), frame.maxY > visibleTop + 0.5 else { continue }
            return Selection(rowId: rowId, inViewport: frame.minY - oldOffsetY)
        }
        return nil
    }
}

/// Anchor selection for a head trim.
///
/// Head trims first use the shared visible-row selector. Only when no
/// surviving row was visible do they fall back to the first surviving message
/// row; that fallback may still carry layout attributes, but a nil-attribute
/// fallback must not absorb tail growth into the old offset.
enum TranscriptHeadTrimAnchor {
    static func select(
        oldRowIds: [TranscriptRowID],
        newRowIds: [TranscriptRowID],
        oldOffsetY: CGFloat,
        visibleTopInset: CGFloat = 0,
        frame: (TranscriptRowID) -> CGRect?
    ) -> TranscriptVisibleRowAnchor.Selection? {
        let surviving = Set(newRowIds)
        if let visible = TranscriptVisibleRowAnchor.select(
            oldRowIds: oldRowIds,
            survivingRowIds: surviving,
            oldOffsetY: oldOffsetY,
            visibleTopInset: visibleTopInset,
            frame: frame
        ) {
            return visible
        }
        let oldIds = Set(oldRowIds)
        guard let fallback = newRowIds.first(where: { rowId in
            guard case .message = rowId else { return false }
            return oldIds.contains(rowId)
        }) else {
            return nil
        }
        return TranscriptVisibleRowAnchor.Selection(
            rowId: fallback,
            inViewport: frame(fallback).map { $0.minY - oldOffsetY }
        )
    }
}

extension TranscriptScrollHost {
    var isDragging: Bool { isUserInteracting }

    var bottomOffsetY: CGFloat {
        max(-adjustedTopInset, contentHeight - viewportHeight + adjustedBottomInset)
    }

    var distanceFromBottom: CGFloat {
        max(0, contentHeight + adjustedBottomInset - (contentOffsetY + viewportHeight))
    }
}
