// Anchor execution, bottom convergence, jump animation and keyboard sync for
// TranscriptCollectionView. The owner keeps the anchor state machine; this
// type runs its decisions and the viewport work they imply.

import SwiftUI
import UIKit
import WhaleReinMobile

/// The scroll-execution seam of `TranscriptCollectionView.Coordinator`.
///
/// The owner keeps the projected rows and the anchor state machine; this type
/// runs the anchor's decisions (bottom convergence, jump animation, geometry
/// compensation and keyboard sync) so the coordinator file stays navigable.
@MainActor
final class TranscriptScrollCoordinator {
    private unowned let owner: TranscriptCollectionView.Coordinator

    init(owner: TranscriptCollectionView.Coordinator) {
        self.owner = owner
    }

    // Anchor-execution state. The anchor itself stays on the owner.
    private var convergenceScheduled = false
    private var needsPostInteractionConverge = false
    private var awaitingInitialReveal = false
    private var didNotifyInitialLayoutReady = false
    var onInitialLayoutReady: (() -> Void)?
    private(set) var isAnimatingKeyboard = false
    private(set) var isPerformingProgrammaticScroll = false
    private var keyboardFence = TranscriptCompletionFence()
    private var revealFence = TranscriptCompletionFence()
    private var keyboardObserver: NSObjectProtocol?
    private var jumpAnimator: UIViewPropertyAnimator?

    deinit {
        if let keyboardObserver {
            NotificationCenter.default.removeObserver(keyboardObserver)
        }
    }

    /// Whether a coalesced convergence pass or a deferred post-interaction
    /// convergence is still owed.
    var hasPendingConvergence: Bool {
        convergenceScheduled || needsPostInteractionConverge
    }

    /// Starts the first-layout reveal: hide the surface, then converge once the
    /// rows have geometry.
    func beginAwaitingInitialReveal() {
        awaitingInitialReveal = true
        owner.collectionView?.alpha = 0
        scheduleBottomConvergence()
    }

    /// Drops this session's pending convergence and reveals the surface again.
    func resetForSession() {
        stopJumpAnimator(syncToPresentation: false)
        keyboardFence.invalidate()
        revealFence.invalidate()
        isAnimatingKeyboard = false
        convergenceScheduled = false
        needsPostInteractionConverge = false
        awaitingInitialReveal = false
        didNotifyInitialLayoutReady = false
        owner.collectionView?.alpha = 1
        perform(owner.anchor.handle(.reset, metrics: .empty))
    }

    /// Honors a deferred post-interaction convergence once a scroll gesture ends.
    func flushPendingPostInteractionConvergeIfNeeded() {
        guard needsPostInteractionConverge else { return }
        flushScheduledConvergence()
    }

    /// Honors any owed coalesced or deferred convergence pass.
    func flushPendingConvergenceIfNeeded() {
        guard hasPendingConvergence else { return }
        flushScheduledConvergence()
    }

    /// Single geometry hook from the collection view: viewport size,
    /// content height (including `0 -> non-zero`) or adjusted insets changed.
    func handleLayoutGeometryChanged(
        visibleBottomDelta: CGFloat = 0,
        preChangeOffsetY: CGFloat? = nil
    ) {
        guard let scrollHost = owner.scrollHost, !owner.isApplyingOffsetPreserving else { return }
        if isAnimatingKeyboard {
            if owner.anchor.state == .pinnedToBottom, !scrollHost.isDragging {
                withProgrammaticScroll {
                    scrollHost.setOffsetY(scrollHost.bottomOffsetY, animated: false)
                }
            }
            return
        }
        // While a jump-to-bottom property animator is running, the model layer
        // already sits at `bottomOffsetY`; forwarding `.layoutGeometryChanged`
        // would prematurely settle `.jumpingToBottom` on frame 1.
        if jumpAnimator?.isRunning == true {
            return
        }
        // If SwiftUI or UIKit changed the effective visible bottom outside an
        // explicit bottom-inset transaction (e.g. bounds shrink/grow or
        // safeAreaInsets.bottom keyboard absorption), shift `.readingHistory`
        // by the same net delta so the content above the composer stays anchored.
        if owner.anchor.state == .readingHistory,
           abs(visibleBottomDelta) > 0.5,
           !scrollHost.isDragging {
            let baseOffsetY = preChangeOffsetY ?? scrollHost.contentOffsetY
            let target = TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: baseOffsetY,
                bottomInsetDelta: visibleBottomDelta,
                minOffset: -scrollHost.adjustedTopInset,
                maxOffset: scrollHost.bottomOffsetY
            )
            if abs(target - scrollHost.contentOffsetY) > 0.5 {
                withProgrammaticScroll {
                    scrollHost.setOffsetY(target, animated: false)
                }
            }
            _ = owner.anchor.handle(.refreshReports, metrics: currentMetrics())
            owner.publishAnchorReports()
            return
        }
        request(.layoutGeometryChanged)
    }

    /// Unified bottom-inset transaction for composer height changes (multi-line
    /// draft, approval/question card, queue strip). Snapshots `oldOffsetY`
    /// before mutating `contentInset.bottom` so shrinking the composer never
    /// double-shifts after UIKit clamps `contentOffset.y`.
    func applyComposerBottomContentInset(_ extraBottomInset: CGFloat) {
        guard let collectionView = owner.collectionView,
              let scrollHost = owner.scrollHost
        else { return }
        let oldOffsetY = scrollHost.contentOffsetY
        let delta = collectionView.performWithoutLayoutGeometryNotification {
            collectionView.applyBottomContentInset(extraBottomInset, notify: false)
        }
        guard abs(delta) > 0.5,
              !isAnimatingKeyboard,
              !owner.isApplyingOffsetPreserving,
              !scrollHost.isDragging
        else { return }
        switch owner.anchor.state {
        case .awaitingInitialLayout:
            request(.layoutGeometryChanged)
        case .pinnedToBottom:
            scheduleBottomConvergence()
        case .jumpingToBottom:
            if jumpAnimator?.isRunning == true {
                startJumpAnimator()
            }
        case .readingHistory:
            let target = TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: oldOffsetY,
                bottomInsetDelta: delta,
                minOffset: -scrollHost.adjustedTopInset,
                maxOffset: scrollHost.bottomOffsetY
            )
            if abs(target - scrollHost.contentOffsetY) > 0.5 {
                withProgrammaticScroll {
                    scrollHost.setOffsetY(target, animated: false)
                }
            }
            _ = owner.anchor.handle(.refreshReports, metrics: currentMetrics())
            owner.publishAnchorReports()
        }
    }

    /// Shifts the viewport in lockstep when the floating composer changes
    /// height (multi-line draft, approval/question card, queue strip) while
    /// the reader is browsing history.
    func handleComposerBottomInsetDelta(_ delta: CGFloat, oldOffsetY: CGFloat? = nil) {
        guard let scrollHost = owner.scrollHost,
              abs(delta) > 0.5,
              !isAnimatingKeyboard,
              !owner.isApplyingOffsetPreserving,
              !scrollHost.isDragging
        else { return }
        guard owner.anchor.state == .readingHistory else { return }
        let target = TranscriptBottomDeltaOffset.targetOffset(
            oldOffsetY: oldOffsetY ?? scrollHost.contentOffsetY,
            bottomInsetDelta: delta,
            minOffset: -scrollHost.adjustedTopInset,
            maxOffset: scrollHost.bottomOffsetY
        )
        if abs(target - scrollHost.contentOffsetY) > 0.5 {
            withProgrammaticScroll {
                scrollHost.setOffsetY(target, animated: false)
            }
        }
        _ = owner.anchor.handle(.refreshReports, metrics: currentMetrics())
        owner.publishAnchorReports()
    }

    /// Preserves the reader's visible row across rotation or split-view
    /// width changes, when every message re-wraps to a new height.
    func handleViewportWidthChanged() {
        guard owner.anchor.state == .readingHistory,
              let collectionView = owner.collectionView,
              let scrollHost = owner.scrollHost,
              let dataSource = owner.dataSource,
              !owner.isApplyingOffsetPreserving
        else { return }
        let oldOffsetY = scrollHost.contentOffsetY
        let visibleTopInset = scrollHost.adjustedTopInset
        let ids = dataSource.snapshot().itemIdentifiers
        guard let selection = TranscriptVisibleRowAnchor.select(
            oldRowIds: ids,
            survivingRowIds: Set(ids),
            oldOffsetY: oldOffsetY,
            visibleTopInset: visibleTopInset,
            frame: { rowId in
                dataSource.indexPath(for: rowId).flatMap { indexPath in
                    collectionView.layoutAttributesForItem(at: indexPath)?.frame
                }
            }
        ), let anchorInViewport = selection.inViewport else { return }
        let anchorRowId = selection.rowId
        RunLoop.main.perform(inModes: [.common]) { [weak self] in
            MainActor.assumeIsolated {
                guard let self,
                      self.owner.anchor.state == .readingHistory,
                      let collectionView = self.owner.collectionView,
                      let scrollHost = self.owner.scrollHost,
                      let dataSource = self.owner.dataSource,
                      !scrollHost.isDragging,
                      let newIndexPath = dataSource.indexPath(for: anchorRowId),
                      let newMinY = collectionView.layoutAttributesForItem(at: newIndexPath)?.frame.minY
                else { return }
                let desiredOffset = self.owner.pagination.clampedOffsetY(newMinY - anchorInViewport, for: scrollHost)
                if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                    self.withProgrammaticScroll {
                        scrollHost.setOffsetY(desiredOffset, animated: false)
                    }
                    _ = self.owner.anchor.handle(.refreshReports, metrics: self.currentMetrics())
                    self.owner.publishAnchorReports()
                }
            }
        }
    }

    private var lastRowIndex: Int? {
        owner.rowIds.isEmpty ? nil : owner.rowIds.count - 1
    }

    func currentMetrics() -> TranscriptScrollMetrics {
        guard let scrollHost = owner.scrollHost else { return .empty }
        return TranscriptScrollMetrics(
            viewportHeight: scrollHost.viewportHeight,
            contentHeight: scrollHost.contentHeight,
            adjustedTopInset: scrollHost.adjustedTopInset,
            adjustedBottomInset: scrollHost.adjustedBottomInset,
            contentOffsetY: scrollHost.contentOffsetY,
            isUserInteracting: scrollHost.isUserInteracting,
            isDragging: scrollHost.isDragging,
            hasRows: !owner.rowIds.isEmpty
        )
    }

    func request(_ event: TranscriptAnchorEvent, allowImmediate: Bool = false) {
        let scrollRequest = owner.anchor.handle(event, metrics: currentMetrics())
        // If new content arrives while a property-animator jump is in flight,
        // retarget smoothly instead of letting the animation end short and
        // snap.
        if event == .contentAppended,
           owner.anchor.state == .jumpingToBottom,
           jumpAnimator?.isRunning == true {
            startJumpAnimator()
            return
        }
        perform(scrollRequest, allowImmediate: allowImmediate)
    }

    private func perform(_ request: TranscriptAnchorScrollRequest, allowImmediate: Bool = false) {
        guard let scrollHost = owner.scrollHost else { return }
        switch request {
        case .none:
            break
        case .convergeImmediately:
            if allowImmediate {
                convergenceScheduled = false
                needsPostInteractionConverge = false
                withProgrammaticScroll {
                    TranscriptBottomConvergence.convergeImmediately(
                        host: scrollHost,
                        lastRowIndex: lastRowIndex
                    )
                }
                revealAfterInitialPin(deferCallback: true)
            } else {
                // Never run layoutNow() or scrollToItem re-entrantly inside
                // layoutSubviews or KVO geometry callbacks.
                scheduleBottomConvergence()
            }
        case .scheduleConverge:
            scheduleBottomConvergence()
        case .animateToBottom:
            if let collectionView = owner.collectionView, scrollHost === collectionView {
                startJumpAnimator()
            } else {
                var didStartAnimation = false
                withProgrammaticScroll {
                    didStartAnimation = TranscriptBottomConvergence.animateToBottom(
                        host: scrollHost,
                        lastRowIndex: lastRowIndex
                    )
                }
                if !didStartAnimation {
                    // Layout already converged the viewport (or the list emptied),
                    // so `scrollViewDidEndScrollingAnimation` will never fire.
                    self.request(.animationEnded)
                    return
                }
            }
        case .cancelProgrammaticScroll:
            stopJumpAnimator()
            withProgrammaticScroll { scrollHost.stopScrolling() }
        }
        owner.publishAnchorReports()
    }

    private func startJumpAnimator() {
        guard let collectionView = owner.collectionView else { return }
        stopJumpAnimator()
        if collectionView.isDecelerating {
            withProgrammaticScroll { collectionView.stopScrolling() }
        }
        guard lastRowIndex != nil,
              collectionView.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold
        else {
            request(.animationEnded)
            return
        }
        withProgrammaticScroll { collectionView.layoutNow() }
        guard collectionView.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold else {
            request(.animationEnded)
            return
        }
        let animator = UIViewPropertyAnimator(duration: 0.3, dampingRatio: 1.0) { [weak self, weak collectionView] in
            guard let self, let collectionView else { return }
            self.withProgrammaticScroll {
                collectionView.setOffsetY(collectionView.bottomOffsetY, animated: false)
            }
        }
        animator.addCompletion { [weak self] position in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.jumpAnimator = nil
                guard position == .end else { return }
                self.request(.animationEnded)
                if self.needsPostInteractionConverge {
                    self.flushScheduledConvergence()
                }
            }
        }
        jumpAnimator = animator
        animator.startAnimation()
    }

    private func stopJumpAnimator(syncToPresentation: Bool = true) {
        guard let animator = jumpAnimator else { return }
        let presentationOffsetY: CGFloat?
        if syncToPresentation,
           let collectionView = owner.collectionView,
           let scrollHost = owner.scrollHost,
           let originY = collectionView.layer.presentation()?.bounds.origin.y {
            presentationOffsetY = owner.pagination.clampedOffsetY(originY, for: scrollHost)
        } else {
            presentationOffsetY = nil
        }
        jumpAnimator = nil
        animator.stopAnimation(true)
        if let presentationOffsetY, let scrollHost = owner.scrollHost {
            withProgrammaticScroll {
                scrollHost.setOffsetY(presentationOffsetY, animated: false)
            }
        }
    }

    /// Marks the scroll calls it wraps as programmatic, so their synchronous
    /// `scrollViewDidScroll` frames cannot be mistaken for reader intent.
    func withProgrammaticScroll(_ body: () -> Void) {
        let wasPerformingProgrammaticScroll = isPerformingProgrammaticScroll
        isPerformingProgrammaticScroll = true
        defer { isPerformingProgrammaticScroll = wasPerformingProgrammaticScroll }
        body()
    }

    /// Coalesces geometry changes and streaming appends into one post-layout
    /// convergence pass on the main run loop.
    func scheduleBottomConvergence() {
        guard !convergenceScheduled else { return }
        convergenceScheduled = true
        // Schedule on the main RunLoop common modes rather than
        // `DispatchQueue.main.async` so deferred post-layout convergence
        // runs reliably both in live UIKit passes and inside synchronous
        // RunLoop-pumped renders (such as snapshot tests).
        RunLoop.main.perform(inModes: [.common]) { [weak self] in
            MainActor.assumeIsolated {
                self?.flushScheduledConvergence()
            }
        }
    }

    /// Honors a pending coalesced convergence once the viewport is free.
    ///
    /// Always clears `convergenceScheduled` on entry so a tap (`isTracking`)
    /// or a transition into `.readingHistory` can never deadlock future
    /// convergence requests.
    func flushScheduledConvergence() {
        convergenceScheduled = false
        guard let scrollHost = owner.scrollHost else {
            needsPostInteractionConverge = false
            return
        }
        guard owner.anchor.state == .pinnedToBottom else {
            needsPostInteractionConverge = false
            if owner.anchor.state == .awaitingInitialLayout,
               awaitingInitialReveal,
               scrollHost.viewportHeight > 0 {
                revealAfterInitialPin()
            }
            return
        }
        guard !isAnimatingKeyboard, !scrollHost.isDragging && !scrollHost.isDecelerating else {
            needsPostInteractionConverge = true
            return
        }
        needsPostInteractionConverge = false
        withProgrammaticScroll {
            TranscriptBottomConvergence.convergeImmediately(
                host: scrollHost,
                lastRowIndex: lastRowIndex
            )
        }
        revealAfterInitialPin()
        owner.publishAnchorReports()
    }

    func revealAfterInitialPin(deferCallback: Bool = false) {
        if awaitingInitialReveal {
            awaitingInitialReveal = false
            UIView.performWithoutAnimation {
                owner.collectionView?.alpha = 1
            }
        }
        guard !didNotifyInitialLayoutReady, let callback = onInitialLayoutReady else { return }
        didNotifyInitialLayoutReady = true
        if deferCallback {
            let token = revealFence.begin()
            RunLoop.main.perform(inModes: [.common]) { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.revealFence.isCurrent(token) else { return }
                    callback()
                }
            }
        } else {
            callback()
        }
    }

    func registerKeyboardObserver() {
        guard keyboardObserver == nil else { return }
        keyboardObserver = NotificationCenter.default.addObserver(
            forName: UIResponder.keyboardWillChangeFrameNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            MainActor.assumeIsolated {
                self?.handleKeyboardWillChangeFrame(notification)
            }
        }
    }

    private func handleKeyboardWillChangeFrame(_ notification: Notification) {
        guard let collectionView = owner.collectionView,
              let scrollHost = owner.scrollHost,
              let payload = KeyboardFramePayload(notification: notification)
        else { return }
        let endFrameInWindow: CGRect
        let referenceBounds: CGRect
        if let window = collectionView.window {
            endFrameInWindow = window.convert(payload.endFrame, from: nil)
            referenceBounds = window.bounds
        } else {
            endFrameInWindow = payload.endFrame
            referenceBounds = UIScreen.main.bounds
        }
        collectionView.rememberKeyboardFrame(
            endFrameInWindow,
            referenceBounds: referenceBounds
        )
        let delta = collectionView.pendingKeyboardBottomInsetDelta(
            endFrameInWindow,
            referenceBounds: referenceBounds
        )
        guard abs(delta) > 0.5 else { return }

        guard !scrollHost.isDragging else {
            keyboardFence.invalidate()
            isAnimatingKeyboard = false
            _ = collectionView.performWithoutLayoutGeometryNotification {
                collectionView.updateKeyboardFrame(
                    endFrameInWindow,
                    referenceBounds: referenceBounds
                )
            }
            _ = owner.anchor.handle(.refreshReports, metrics: currentMetrics())
            owner.publishAnchorReports()
            return
        }

        if scrollHost.isDecelerating {
            withProgrammaticScroll { scrollHost.stopScrolling() }
        }
        let oldOffsetY = scrollHost.contentOffsetY

        let newBottomOffsetY = max(
            -scrollHost.adjustedTopInset,
            scrollHost.contentHeight - scrollHost.viewportHeight + scrollHost.adjustedBottomInset + delta
        )
        let targetOffsetY: CGFloat
        switch owner.anchor.state {
        case .awaitingInitialLayout:
            keyboardFence.invalidate()
            isAnimatingKeyboard = false
            _ = collectionView.performWithoutLayoutGeometryNotification {
                collectionView.updateKeyboardFrame(
                    endFrameInWindow,
                    referenceBounds: referenceBounds
                )
            }
            return
        case .pinnedToBottom:
            targetOffsetY = newBottomOffsetY
        case .jumpingToBottom:
            stopJumpAnimator(syncToPresentation: false)
            _ = owner.anchor.handle(.animationEnded, metrics: currentMetrics())
            targetOffsetY = newBottomOffsetY
        case .readingHistory:
            targetOffsetY = TranscriptBottomDeltaOffset.targetOffset(
                oldOffsetY: oldOffsetY,
                bottomInsetDelta: delta,
                minOffset: -scrollHost.adjustedTopInset,
                maxOffset: newBottomOffsetY
            )
        }

        needsPostInteractionConverge = false
        if payload.duration > 0 {
            // Each animation owns the flag and the convergence work only
            // until a newer keyboard event starts. An interrupted
            // animation's completion still arrives after the interruption;
            // releasing the flag there would re-enable layout paths while
            // the replacement animation is still running.
            let token = keyboardFence.begin()
            isAnimatingKeyboard = true
            UIView.animate(
                withDuration: payload.duration,
                delay: 0,
                options: [payload.animationOptions, .beginFromCurrentState]
            ) {
                self.withProgrammaticScroll {
                    _ = collectionView.performWithoutLayoutGeometryNotification {
                        collectionView.updateKeyboardFrame(
                            endFrameInWindow,
                            referenceBounds: referenceBounds
                        )
                    }
                    scrollHost.setOffsetY(targetOffsetY, animated: false)
                }
            } completion: { [weak self] _ in
                guard let self, self.keyboardFence.isCurrent(token) else { return }
                self.isAnimatingKeyboard = false
                if self.owner.anchor.state == .awaitingInitialLayout {
                    self.request(.layoutGeometryChanged)
                } else if self.owner.anchor.state == .pinnedToBottom,
                   !scrollHost.isDragging,
                   !scrollHost.isDecelerating,
                   scrollHost.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold {
                    self.scheduleBottomConvergence()
                }
                _ = self.owner.anchor.handle(.refreshReports, metrics: self.currentMetrics())
                self.owner.publishAnchorReports()
            }
        } else {
            // A non-animated change supersedes any in-flight animation, so
            // it drops that animation's token and releases the flag itself:
            // the superseded completion is a no-op and can no longer do it.
            keyboardFence.invalidate()
            isAnimatingKeyboard = false
            withProgrammaticScroll {
                _ = collectionView.performWithoutLayoutGeometryNotification {
                    collectionView.updateKeyboardFrame(
                        endFrameInWindow,
                        referenceBounds: referenceBounds
                    )
                }
                scrollHost.setOffsetY(targetOffsetY, animated: false)
            }
            _ = owner.anchor.handle(.refreshReports, metrics: currentMetrics())
            owner.publishAnchorReports()
        }
    }
}
