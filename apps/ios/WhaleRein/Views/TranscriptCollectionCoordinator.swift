// Coordinator for TranscriptCollectionView: row application and the reader
// intent that drives the scroll anchor.
//
// Display projection lives in `TranscriptDisplayBuilder` (pure value logic) and
// scroll intent lives in `TranscriptScrollAnchor` (one explicit four-state
// machine). This type owns the projected rows, the anchor and the diffable data
// source; the anchor's execution half lives in `TranscriptScrollCoordinator`
// and older-history/offset preservation in `TranscriptPaginationCoordinator`,
// so there is exactly one place where the transcript scrolls itself.

import SwiftUI
import UIKit
import WhaleReinMobile

/// Monotonic fence for one-shot completions that release state owned by a newer
/// request.
///
/// The older-history prefetch flag and the keyboard animation flag are both
/// owned by whichever request started last. A completion can arrive after a
/// newer request began, or after a session reset: clearing the flag there would
/// release state the newer owner still needs. Tokens are never reused, so a
/// completion compares its token with the newest one and does nothing when it
/// lost ownership.
struct TranscriptCompletionFence {
    private var generation: UInt64 = 0

    /// Claims ownership for a new in-flight request and returns its token.
    mutating func begin() -> UInt64 {
        generation &+= 1
        return generation
    }

    /// Drops every in-flight token without claiming a new one, so pending
    /// completions become no-ops.
    mutating func invalidate() {
        generation &+= 1
    }

    /// Whether `token` still belongs to the newest claim.
    func isCurrent(_ token: UInt64) -> Bool {
        token == generation
    }
}

extension TranscriptCollectionView {
    @MainActor
    final class Coordinator: NSObject, UICollectionViewDelegate, UIGestureRecognizerDelegate {
        private(set) var bridge: AppStateBridge
        private var hostId: String
        private var sessionId: String
        private var reasoningVisible = false
        private var wrapCodeLines = false
        private var onReuseInComposer: ((String) -> Void)?
        private var onDismissKeyboard: (() -> Void)?
        weak var dismissTapGesture: UITapGestureRecognizer?
        private var pendingDismissKeyboard = false
        private let isNearBottomBinding: Binding<Bool>
        private let hasUnreadBelowBinding: Binding<Bool>

        private(set) weak var collectionView: TranscriptUIKitCollectionView?
        /// Scroll surface the anchor talks to. Production wires the collection
        /// view; tests substitute a fake so intent transitions and the bottom
        /// convergence primitives run without a rendered cell hierarchy.
        private(set) weak var scrollHost: (any TranscriptScrollHost)?
        private(set) var dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>?

        private var builder = TranscriptDisplayBuilder()
        var anchor = TranscriptScrollAnchor()
        private var rowsById: [String: TranscriptMessageRow] = [:]
        private(set) var rowIds: [TranscriptRowID] = []
        private var hasAppliedRows = false

        private var lastConversationRevision: UInt64?
        private var lastReasoningVisible: Bool?
        private var lastWrapCodeLines: Bool?
        private var lastShowsWorking = false
        private var lastIsRunning = false
        private var lastScrollTrigger = 0
        private var lastLiveLength = 0
        private var needsDeferredUpdate = false
        var isApplyingOffsetPreserving = false
        private var reportScheduled = false
        private var prewarmTask: Task<Void, Never>?
        private var prewarmedMarkdownIds: Set<String> = []

        /// Anchor execution, bottom convergence, jump animation and keyboard
        /// sync. Created lazily because it receives the coordinator as an
        /// explicit owner dependency.
        private lazy var scroll = TranscriptScrollCoordinator(owner: self)
        /// Older-history prefetch and offset-preserving snapshot application.
        private(set) lazy var pagination = TranscriptPaginationCoordinator(owner: self)

        /// Allows `TranscriptCollectionLayout` to offset-compensate self-sizing
        /// cells strictly above the visible top edge while browsing history.
        var shouldCompensateAboveViewportSelfSizing: Bool {
            anchor.state == .readingHistory
                && !isApplyingOffsetPreserving
                && !scroll.isAnimatingKeyboard
        }

        init(
            bridge: AppStateBridge,
            hostId: String,
            sessionId: String,
            isNearBottom: Binding<Bool>,
            hasUnreadBelow: Binding<Bool>,
            onInitialLayoutReady: (() -> Void)? = nil,
            onReuseInComposer: ((String) -> Void)? = nil,
            onDismissKeyboard: (() -> Void)? = nil
        ) {
            self.bridge = bridge
            self.hostId = hostId
            self.sessionId = sessionId
            self.isNearBottomBinding = isNearBottom
            self.hasUnreadBelowBinding = hasUnreadBelow
            self.onReuseInComposer = onReuseInComposer
            self.onDismissKeyboard = onDismissKeyboard
            super.init()
            self.scroll.onInitialLayoutReady = onInitialLayoutReady
        }

        func configure(
            collectionView: TranscriptUIKitCollectionView,
            scrollHost: (any TranscriptScrollHost)? = nil
        ) {
            self.collectionView = collectionView
            self.scrollHost = scrollHost ?? collectionView
            scroll.registerKeyboardObserver()

            let historyRegistration = UICollectionView.CellRegistration<UICollectionViewCell, Void> {
                [weak self] cell, _, _ in
                guard let self else { return }
                cell.backgroundConfiguration = .clear()
                cell.contentConfiguration = UIHostingConfiguration {
                    ConversationHistoryHeaderView(bridge: self.bridge)
                        .frame(maxWidth: 820)
                        .frame(maxWidth: .infinity)
                }
                .margins(.all, EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
            }

            let messageRegistration = UICollectionView.CellRegistration<UICollectionViewCell, String> {
                [weak self] cell, _, itemId in
                guard let self, let row = self.rowsById[itemId] else { return }
                cell.backgroundConfiguration = .clear()
                let bridge = self.bridge
                let reasoningVisible = self.reasoningVisible
                let wrapCodeLines = self.wrapCodeLines
                let hostId = self.hostId
                let sessionId = self.sessionId
                let onReuseInComposer = self.onReuseInComposer
                cell.contentConfiguration = UIHostingConfiguration {
                    MessageRowView(
                        bridge: bridge,
                        item: row.item,
                        reasoningVisible: reasoningVisible,
                        wrapCodeLines: wrapCodeLines,
                        hostId: hostId,
                        sessionId: sessionId,
                        showsTimeDivider: row.showsTimeDivider,
                        isTurnEnd: row.isTurnEnd,
                        isActiveWorkStep: row.isActiveWorkStep,
                        precedingWorkBlocks: row.precedingWork,
                        expandedBlockIds: row.expandedKeys,
                        onToggleExpand: { [weak self] key in
                            self?.toggleBlockExpansion(rowId: .message(itemId), itemId: itemId, key: key)
                        },
                        onInlineLayoutToggle: { [weak self] in
                            self?.handleInlineLayoutToggle()
                        },
                        onReuseInComposer: onReuseInComposer
                    )
                    .id(row.item.id)
                    .transaction { $0.animation = nil }
                    .frame(maxWidth: 820)
                    .frame(maxWidth: .infinity)
                }
                .margins(.all, EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
            }

            let workingRegistration = UICollectionView.CellRegistration<UICollectionViewCell, Void> {
                [weak self] cell, _, _ in
                guard let self else { return }
                cell.backgroundConfiguration = .clear()
                let bridge = self.bridge
                let wrapCodeLines = self.wrapCodeLines
                cell.contentConfiguration = UIHostingConfiguration {
                    WorkingPreviewView(
                        bridge: bridge,
                        wrapCodeLines: wrapCodeLines,
                        onInlineLayoutToggle: { [weak self] in
                            self?.handleInlineLayoutToggle()
                        }
                    )
                    .frame(maxWidth: 820)
                    .frame(maxWidth: .infinity)
                }
                .margins(.all, EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
            }

            dataSource = UICollectionViewDiffableDataSource<Int, TranscriptRowID>(
                collectionView: collectionView
            ) { collectionView, indexPath, itemIdentifier in
                switch itemIdentifier {
                case .historyHeader:
                    collectionView.dequeueConfiguredReusableCell(
                        using: historyRegistration,
                        for: indexPath,
                        item: ()
                    )
                case .message(let itemId):
                    collectionView.dequeueConfiguredReusableCell(
                        using: messageRegistration,
                        for: indexPath,
                        item: itemId
                    )
                case .working:
                    collectionView.dequeueConfiguredReusableCell(
                        using: workingRegistration,
                        for: indexPath,
                        item: ()
                    )
                }
            }
        }

        func update(
            bridge: AppStateBridge,
            reasoningVisible: Bool,
            wrapCodeLines: Bool = false,
            hostId: String,
            sessionId: String,
            scrollToBottomTrigger: Int,
            bottomContentInset: CGFloat? = nil,
            onInitialLayoutReady: (() -> Void)? = nil,
            onReuseInComposer: ((String) -> Void)? = nil,
            onDismissKeyboard: (() -> Void)? = nil
        ) {
            guard collectionView != nil, let dataSource else { return }

            let sessionChanged = self.hostId != hostId || self.sessionId != sessionId
            // Compare against the last applied value (not the stored one) so a
            // wrap change deferred during a drag still reconfigures on replay.
            let wrapChanged = !sessionChanged && hasAppliedRows && wrapCodeLines != lastWrapCodeLines
            self.bridge = bridge
            self.reasoningVisible = reasoningVisible
            self.wrapCodeLines = wrapCodeLines
            self.onReuseInComposer = onReuseInComposer
            self.onDismissKeyboard = onDismissKeyboard
            self.hostId = hostId
            self.sessionId = sessionId
            if let onInitialLayoutReady {
                scroll.onInitialLayoutReady = onInitialLayoutReady
            }

            if sessionChanged {
                resetSession()
            }
            if let bottomContentInset {
                scroll.applyComposerBottomContentInset(bottomContentInset)
            }

            let conversation = bridge.conversation
            let isLive = conversation?.availability == .live
            let isRunning = bridge.isConversationRunning
            let showsWorking = isLive && (!bridge.live.isEmpty || conversation?.working == true)
            let forceScroll = scrollToBottomTrigger != lastScrollTrigger
            lastScrollTrigger = scrollToBottomTrigger

            let liveLength = bridge.live.text.count
                + bridge.live.reasoning.count
                + bridge.live.tools.count
            // Only real growth is a bottom append. Trimmed/cleared live
            // reasoning is a removal, not unread content below the reader.
            let liveGrew = liveLength > lastLiveLength
            lastLiveLength = liveLength

            // O(1) fast path during high-frequency live streaming: when Core's
            // conversation revision and presentation flags are unchanged, skip
            // projection and DiffableDataSource work completely.
            if !sessionChanged,
               hasAppliedRows,
               !needsDeferredUpdate,
               conversation?.revision == lastConversationRevision,
               reasoningVisible == lastReasoningVisible,
               wrapCodeLines == lastWrapCodeLines,
               showsWorking == lastShowsWorking,
               isRunning == lastIsRunning {
                if forceScroll {
                    scroll.request(.jumpRequested)
                } else if liveGrew {
                    scroll.request(.contentAppended)
                }
                return
            }

            let projection = builder.project(
                timeline: conversation?.timeline ?? [],
                history: conversation?.history,
                reasoningVisible: reasoningVisible,
                isRunning: isRunning,
                liveIsEmpty: bridge.live.isEmpty,
                showsWorking: showsWorking,
                currentRowIds: rowIds,
                expandedBlockIds: bridge.expandedBlockIds
            )
            // A code-wrap preference change re-renders every message cell so
            // visible code blocks pick up the new default. Reconfiguring is
            // required: an unchanged snapshot alone would leave the hosting
            // configurations (and their per-block state) in place.
            var changedRows = projection.changedRows
            if wrapChanged {
                var seen = Set(changedRows)
                for rowId in projection.rowIds {
                    guard case .message = rowId, seen.insert(rowId).inserted else { continue }
                    changedRows.append(rowId)
                }
            }
            let currentIds = dataSource.snapshot().itemIdentifiers
            let isPureTailAppend = projection.rowIds.count >= currentIds.count
                && Array(projection.rowIds.prefix(currentIds.count)) == currentIds
                && changedRows.isEmpty

            // Never fight an active finger drag with a non-tail structural
            // snapshot (e.g. older-history prepend arriving mid-drag). Defer
            // until the finger lifts and re-project the latest snapshot.
            if !sessionChanged,
               !forceScroll,
               anchor.state == .readingHistory,
               scrollHost?.isDragging == true,
               !isPureTailAppend {
                needsDeferredUpdate = true
                return
            }
            needsDeferredUpdate = false

            lastConversationRevision = conversation?.revision
            lastReasoningVisible = reasoningVisible
            lastWrapCodeLines = wrapCodeLines
            lastShowsWorking = showsWorking
            lastIsRunning = isRunning

            rowsById = projection.rowsById
            rowIds = projection.rowIds
            let tailGrew = projection.didAppendOrToggleWorking || liveGrew

            prewarmLargeMarkdownIfNeeded(conversation?.timeline ?? [])

            // Unified reader-anchor policy: whenever the reader is browsing
            // history and a snapshot changes anything other than a pure tail
            // append (reasoning toggle, turn-end work-step folding, attachment
            // state updates, prepends, or head trims), preserve the first
            // visible surviving row in the viewport.
            let preserveReaderAnchor = !forceScroll
                && anchor.state == .readingHistory
                && !isPureTailAppend

            if currentIds != projection.rowIds || !changedRows.isEmpty {
                var snapshot = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
                snapshot.appendSections([0])
                snapshot.appendItems(projection.rowIds, toSection: 0)
                if !changedRows.isEmpty {
                    snapshot.reconfigureItems(changedRows)
                }
                if projection.isPrepend {
                    pagination.applyPrependPreservingOffset(snapshot: snapshot, dataSource: dataSource)
                } else if projection.isHeadTrim {
                    pagination.applyHeadTrimPreservingOffset(
                        snapshot: snapshot,
                        dataSource: dataSource,
                        hasTailAppend: tailGrew
                    )
                } else if preserveReaderAnchor {
                    pagination.applyReaderAnchorPreservingOffset(snapshot: snapshot, dataSource: dataSource)
                } else {
                    UIView.performWithoutAnimation {
                        CATransaction.begin()
                        CATransaction.setDisableActions(true)
                        dataSource.apply(snapshot, animatingDifferences: false)
                        CATransaction.commit()
                    }
                }
            }

            if !projection.isEmpty {
                hasAppliedRows = true
            }

            let wasAwaitingInitialLayout = anchor.state == .awaitingInitialLayout
            if forceScroll {
                scroll.request(.jumpRequested)
            } else if projection.isPrepend {
                if anchor.state == .jumpingToBottom {
                    // The offset-preserving apply cancels the in-flight jump
                    // animation, so its completion callback never arrives;
                    // reconcile it like an animation end instead of stranding
                    // the anchor mid-jump.
                    scroll.request(.animationEnded)
                } else {
                    // Preserving the offset is preserving the reader's position,
                    // so the anchor must not move; only refresh its reports.
                    publishAnchorReports()
                }
            } else if projection.isHeadTrim {
                if anchor.state == .jumpingToBottom {
                    // Like a prepend, shifting the offset cancels the in-flight
                    // jump; reconcile instead of waiting for its callback.
                    scroll.request(.animationEnded)
                } else if tailGrew {
                    scroll.request(.contentAppended)
                } else {
                    // rowsReady re-pins a pinned anchor, refreshes a reading
                    // anchor's distance, and finishes an initial layout.
                    scroll.request(.rowsReady, allowImmediate: true)
                }
            } else if tailGrew {
                scroll.request(.contentAppended, allowImmediate: wasAwaitingInitialLayout)
            } else {
                scroll.request(.rowsReady, allowImmediate: true)
            }

            if !rowIds.isEmpty, anchor.state == .awaitingInitialLayout {
                // Ensure a deferred reveal check runs even if geometry sampling
                // already observed the viewport size before rows arrived.
                scroll.beginAwaitingInitialReveal()
            } else {
                // Readiness is about the transcript surface being laid out, not
                // about how many rows the current projection exposes. A turn
                // whose only content is hidden reasoning projects zero rows, and
                // `ConversationView` would otherwise keep its loading indicator
                // up and hide the composer forever because it gates the composer
                // on this one-shot callback.
                scroll.revealAfterInitialPin(deferCallback: true)
            }
        }

        /// Toggles an inline work/tool disclosure while keeping the tapped
        /// row's top edge anchored in the viewport so it never jumps away from
        /// the reader's thumb.
        func toggleBlockExpansion(rowId: TranscriptRowID, itemId: String, key: String) {
            pendingDismissKeyboard = false
            guard let collectionView, let scrollHost, let dataSource,
                  let existing = rowsById[itemId],
                  let indexPath = dataSource.indexPath(for: rowId)
            else {
                bridge.toggleBlockExpansion(key)
                return
            }

            let anchorInViewport: CGFloat? = collectionView
                .layoutAttributesForItem(at: indexPath)
                .map { $0.frame.minY - scrollHost.contentOffsetY }

            bridge.toggleBlockExpansion(key)
            let scopedKeys = builder.updateExpandedKeys(
                for: itemId,
                expandedBlockIds: bridge.expandedBlockIds
            )
            rowsById[itemId] = TranscriptMessageRow(
                item: existing.item,
                isActiveWorkStep: existing.isActiveWorkStep,
                precedingWork: existing.precedingWork,
                showsTimeDivider: existing.showsTimeDivider,
                isTurnEnd: existing.isTurnEnd,
                expandedKeys: scopedKeys
            )

            // Transition the scroll anchor out of `pinnedToBottom` before
            // layout runs so self-sizing growth does not yank the header up.
            if scrollHost.isDecelerating {
                scroll.withProgrammaticScroll { scrollHost.stopScrolling() }
            }
            scroll.request(.readerToggledExpansion)

            var snapshot = dataSource.snapshot()
            guard snapshot.indexOfItem(rowId) != nil else { return }
            snapshot.reconfigureItems([rowId])

            scroll.withProgrammaticScroll {
                UIView.performWithoutAnimation {
                    CATransaction.begin()
                    CATransaction.setDisableActions(true)
                    dataSource.apply(snapshot, animatingDifferences: false)
                    scrollHost.layoutNow()
                    if let anchorInViewport,
                       let newIndexPath = dataSource.indexPath(for: rowId),
                       let newMinY = collectionView.layoutAttributesForItem(at: newIndexPath)?.frame.minY {
                        let desiredOffset = pagination.clampedOffsetY(newMinY - anchorInViewport, for: scrollHost)
                        if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                            scrollHost.setOffsetY(desiredOffset, animated: false)
                        }
                    }
                    CATransaction.commit()
                }
            }

            // Refresh distance/near-bottom reports without re-entering
            // `.pinnedToBottom` (even if deceleration had just been active).
            _ = anchor.handle(.refreshReports, metrics: scroll.currentMetrics())
            publishAnchorReports()
        }

        /// Single geometry hook from the collection view: viewport size,
        /// content height (including `0 -> non-zero`) or adjusted insets changed.
        func handleLayoutGeometryChanged(
            visibleBottomDelta: CGFloat = 0,
            preChangeOffsetY: CGFloat? = nil
        ) {
            scroll.handleLayoutGeometryChanged(
                visibleBottomDelta: visibleBottomDelta,
                preChangeOffsetY: preChangeOffsetY
            )
        }

        /// Applies a composer height change inside one bottom-inset transaction
        /// so shrinking the composer never double-shifts after UIKit clamps.
        func applyComposerBottomContentInset(_ extraBottomInset: CGFloat) {
            scroll.applyComposerBottomContentInset(extraBottomInset)
        }

        /// Shifts the viewport in lockstep when the floating composer changes
        /// height while the reader is browsing history.
        func handleComposerBottomInsetDelta(_ delta: CGFloat) {
            scroll.handleComposerBottomInsetDelta(delta)
        }

        @objc func handleTranscriptBackgroundTap() {
            pendingDismissKeyboard = true
            RunLoop.main.perform(inModes: [.common]) { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.pendingDismissKeyboard else { return }
                    self.pendingDismissKeyboard = false
                    self.onDismissKeyboard?()
                }
            }
        }

        func gestureRecognizer(_ gestureRecognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
            guard gestureRecognizer === dismissTapGesture else { return true }
            var view: UIView? = touch.view
            while let current = view, current !== collectionView {
                if current is UIControl || current is UITextView {
                    return false
                }
                view = current.superview
            }
            return true
        }

        func gestureRecognizer(
            _ gestureRecognizer: UIGestureRecognizer,
            shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer
        ) -> Bool {
            gestureRecognizer === dismissTapGesture
        }

        /// Preserves the reader's visible row across rotation or split-view
        /// width changes, when every message re-wraps to a new height.
        func handleViewportWidthChanged() {
            scroll.handleViewportWidthChanged()
        }

        /// Called when a cell-internal disclosure (code fold/wrap, table rows,
        /// `<details>`, or live reasoning preview) is toggled by the reader so
        /// self-sizing growth does not yank the viewport back to the bottom.
        func handleInlineLayoutToggle() {
            pendingDismissKeyboard = false
            scroll.request(.readerToggledExpansion)
        }

        // MARK: - Reader intent and scroll delegate

        func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
            if let scrollHost, scrollHost.contentOffsetY > -scrollHost.adjustedTopInset + 1 {
                scroll.request(.scrolledToTop)
            }
            return true
        }

        func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
            pendingDismissKeyboard = false
            scroll.revealAfterInitialPin()
            scroll.request(.willBeginDragging)
        }

        func scrollViewWillEndDragging(
            _ scrollView: UIScrollView,
            withVelocity velocity: CGPoint,
            targetContentOffset: UnsafeMutablePointer<CGPoint>
        ) {
            scroll.request(
                .willEndDragging(
                    velocityY: velocity.y,
                    targetOffsetY: targetContentOffset.pointee.y
                )
            )
        }

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            // Programmatic scrolls fire `scrollViewDidScroll` synchronously, and
            // a deceleration flag can still read as true at that instant. Feeding
            // those frames to the anchor would misread a jump as a reader drag.
            guard !isApplyingOffsetPreserving,
                  !scroll.isPerformingProgrammaticScroll
            else {
                return
            }
            scroll.request(.didScroll)
            pagination.maybePrefetchOlderHistory()
        }


        func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
            guard !decelerate else { return }
            // UIKit does not guarantee a final non-interacting `didScroll`
            // before the drag ends. Settle an interrupted downward fling here so
            // the deferred convergence below cannot snap a reader who stopped
            // above the tail.
            scroll.request(.interactionEnded)
            if needsDeferredUpdate {
                applyDeferredUpdateIfNeeded()
            }
            scroll.flushPendingPostInteractionConvergeIfNeeded()
        }

        func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
            // Deceleration can stop short (or be interrupted) without a
            // trailing non-interacting `didScroll`. Report the end of the
            // interaction before flushing any convergence deferred during the
            // fling, so an interrupted downward fling hands the position to
            // the reader instead of sliding to the bottom.
            scroll.request(.interactionEnded)
            if needsDeferredUpdate {
                applyDeferredUpdateIfNeeded()
            }
            scroll.flushPendingPostInteractionConvergeIfNeeded()
        }

        private func applyDeferredUpdateIfNeeded() {
            guard needsDeferredUpdate else { return }
            update(
                bridge: bridge,
                reasoningVisible: reasoningVisible,
                wrapCodeLines: wrapCodeLines,
                hostId: hostId,
                sessionId: sessionId,
                scrollToBottomTrigger: lastScrollTrigger,
                onInitialLayoutReady: scroll.onInitialLayoutReady,
                onReuseInComposer: onReuseInComposer,
                onDismissKeyboard: onDismissKeyboard
            )
        }

        func scrollViewDidEndScrollingAnimation(_ scrollView: UIScrollView) {
            scroll.request(.animationEnded, allowImmediate: true)
            scroll.flushPendingConvergenceIfNeeded()
        }

        // MARK: - Anchor execution











        // MARK: - Keyboard sync



        private func resetSession() {
            builder.reset()
            rowsById.removeAll()
            rowIds = []
            hasAppliedRows = false
            lastConversationRevision = nil
            lastReasoningVisible = nil
            lastWrapCodeLines = nil
            lastShowsWorking = false
            lastIsRunning = false
            lastLiveLength = 0
            needsDeferredUpdate = false
            // Clearing the flag is what unblocks prefetching for the new
            // session; invalidating the fence keeps the previous session's
            // in-flight completion from clearing a flag the new session re-took.
            pagination.resetForSession()
            // Stop warming the previous session's Markdown bodies; the detached
            // parse loop cannot be cancelled otherwise.
            prewarmTask?.cancel()
            prewarmedMarkdownIds.removeAll()
            scroll.resetForSession()
        }

        /// Pre-parses large committed Markdown bodies (> 8 KB) off the main
        /// actor into `StreamMarkdownEngine`'s cache so scrolling up into them
        /// renders synchronously on the first frame without a 0-height jump.
        private func prewarmLargeMarkdownIfNeeded(_ timeline: [TimelineItem]) {
            let syncLimit = 8_192
            let options = defaultMarkdownParseOptions()
            var textsToWarm: [String] = []
            for item in timeline where item.role == .assistant && item.state == .committed {
                guard prewarmedMarkdownIds.insert(item.itemId).inserted else { continue }
                for block in item.blocks {
                    if case .text(let text) = block.payload,
                       text.utf8.count > syncLimit,
                       StreamMarkdownEngine.cachedDocument(text, options: options) == nil {
                        textsToWarm.append(text)
                    }
                }
            }
            guard !textsToWarm.isEmpty else { return }
            // Keep a handle so a session switch can stop the remaining parses;
            // an un-cancellable loop would otherwise keep warming the previous
            // session's bodies and cache entries after the switch.
            prewarmTask = Task.detached(priority: .utility) {
                for text in textsToWarm {
                    if Task.isCancelled { return }
                    _ = StreamMarkdownEngine.parse(text, options: options)
                }
            }
        }

        // MARK: - SwiftUI reports

        /// Publishes the anchor's reports to SwiftUI.
        ///
        /// A frame can carry several samples (a drag frame that flips the button,
        /// then a jump that flips it back). Capturing the value at scheduling time
        /// would let the earlier, stale sample win once the block ran, because the
        /// dedupe check would have already seen the old binding value. So one
        /// delivery per frame reads the anchor at delivery time instead.
        func publishAnchorReports() {
            guard !reportScheduled else { return }
            reportScheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.reportScheduled = false
                let isNearBottom = self.anchor.isNearBottom
                let hasUnreadBelow = self.anchor.hasUnreadBelow
                if self.isNearBottomBinding.wrappedValue != isNearBottom {
                    self.isNearBottomBinding.wrappedValue = isNearBottom
                }
                if self.hasUnreadBelowBinding.wrappedValue != hasUnreadBelow {
                    self.hasUnreadBelowBinding.wrappedValue = hasUnreadBelow
                }
                // A sample landed while this delivery was queued; publish it too.
                if self.anchor.isNearBottom != isNearBottom
                    || self.anchor.hasUnreadBelow != hasUnreadBelow {
                    self.publishAnchorReports()
                }
            }
        }
    }
}
