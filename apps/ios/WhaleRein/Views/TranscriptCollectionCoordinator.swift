// Coordinator for TranscriptCollectionView: row application, zero-jump
// older-history prepends, and the transcript scroll anchor wiring.
//
// Display projection lives in `TranscriptDisplayBuilder` (pure value logic) and
// scroll intent lives in `TranscriptScrollAnchor` (one explicit four-state
// machine). This file only moves rows into the diffable data source and
// executes the anchor's decisions, so there is exactly one place where the
// transcript scrolls itself.

import SwiftUI
import UIKit
import WhaleReinMobile

extension TranscriptCollectionView {
    @MainActor
    final class Coordinator: NSObject, UICollectionViewDelegate {
        private var bridge: AppStateBridge
        private var hostId: String
        private var sessionId: String
        private var reasoningVisible = false
        private let isNearBottomBinding: Binding<Bool>
        private let hasUnreadBelowBinding: Binding<Bool>

        private weak var collectionView: TranscriptUIKitCollectionView?
        /// Scroll surface the anchor talks to. Production wires the collection
        /// view; tests substitute a fake so intent transitions and the bottom
        /// convergence primitives run without a rendered cell hierarchy.
        private weak var scrollHost: (any TranscriptScrollHost)?
        private(set) var dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>?

        private var builder = TranscriptDisplayBuilder()
        private(set) var anchor = TranscriptScrollAnchor()
        private var rowsById: [String: TranscriptMessageRow] = [:]
        private var rowIds: [TranscriptRowID] = []
        private var hasAppliedRows = false

        private var lastConversationRevision: UInt64?
        private var lastReasoningVisible: Bool?
        private var lastShowsWorking = false
        private var lastIsRunning = false
        private var lastScrollTrigger = 0
        private var lastLiveLength = 0
        private var pendingConverge = false
        private var isApplyingRows = false
        private var isApplyingPrepend = false
        private var isConverging = false
        private var isPerformingProgrammaticScroll = false
        private var reportScheduled = false

        init(
            bridge: AppStateBridge,
            hostId: String,
            sessionId: String,
            isNearBottom: Binding<Bool>,
            hasUnreadBelow: Binding<Bool>
        ) {
            self.bridge = bridge
            self.hostId = hostId
            self.sessionId = sessionId
            self.isNearBottomBinding = isNearBottom
            self.hasUnreadBelowBinding = hasUnreadBelow
        }

        func configure(
            collectionView: TranscriptUIKitCollectionView,
            scrollHost: (any TranscriptScrollHost)? = nil
        ) {
            self.collectionView = collectionView
            self.scrollHost = scrollHost ?? collectionView

            let historyRegistration = UICollectionView.CellRegistration<UICollectionViewCell, Void> {
                [weak self] cell, _, _ in
                guard let self else { return }
                cell.backgroundConfiguration = .clear()
                cell.contentConfiguration = UIHostingConfiguration {
                    ConversationHistoryHeaderView(bridge: self.bridge)
                }
                .margins(.all, EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
            }

            let messageRegistration = UICollectionView.CellRegistration<UICollectionViewCell, String> {
                [weak self] cell, _, itemId in
                guard let self, let row = self.rowsById[itemId] else { return }
                cell.backgroundConfiguration = .clear()
                let bridge = self.bridge
                let reasoningVisible = self.reasoningVisible
                let hostId = self.hostId
                let sessionId = self.sessionId
                cell.contentConfiguration = UIHostingConfiguration {
                    MessageRowView(
                        bridge: bridge,
                        item: row.item,
                        reasoningVisible: reasoningVisible,
                        hostId: hostId,
                        sessionId: sessionId,
                        showsTimeDivider: row.showsTimeDivider,
                        isTurnEnd: row.isTurnEnd,
                        isActiveWorkStep: row.isActiveWorkStep,
                        precedingWorkBlocks: row.precedingWork,
                        expandedBlockIds: row.expandedKeys,
                        onToggleExpand: { [weak self] key in
                            self?.toggleBlockExpansion(rowId: .message(itemId), itemId: itemId, key: key)
                        }
                    )
                    .id(row.item.id)
                    .transaction { $0.animation = nil }
                }
                .margins(.all, EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
            }

            let workingRegistration = UICollectionView.CellRegistration<UICollectionViewCell, Void> {
                [weak self] cell, _, _ in
                guard let self else { return }
                cell.backgroundConfiguration = .clear()
                let bridge = self.bridge
                cell.contentConfiguration = UIHostingConfiguration {
                    WorkingPreviewView(bridge: bridge)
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
            hostId: String,
            sessionId: String,
            scrollToBottomTrigger: Int
        ) {
            guard collectionView != nil, let dataSource else { return }

            let sessionChanged = self.hostId != hostId || self.sessionId != sessionId
            self.bridge = bridge
            self.reasoningVisible = reasoningVisible
            self.hostId = hostId
            self.sessionId = sessionId

            if sessionChanged {
                resetSession()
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
            let liveGrew = liveLength != lastLiveLength && liveLength > 0
            lastLiveLength = liveLength

            // O(1) fast path during high-frequency live streaming: when Core's
            // conversation revision and presentation flags are unchanged, skip
            // projection and DiffableDataSource work completely.
            if !sessionChanged,
               hasAppliedRows,
               conversation?.revision == lastConversationRevision,
               reasoningVisible == lastReasoningVisible,
               showsWorking == lastShowsWorking,
               isRunning == lastIsRunning {
                if forceScroll {
                    request(.jumpRequested)
                } else if liveGrew {
                    request(.contentAppended)
                }
                return
            }

            lastConversationRevision = conversation?.revision
            lastReasoningVisible = reasoningVisible
            lastShowsWorking = showsWorking
            lastIsRunning = isRunning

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
            rowsById = projection.rowsById
            rowIds = projection.rowIds

            let currentIds = dataSource.snapshot().itemIdentifiers
            if currentIds != projection.rowIds || !projection.changedRows.isEmpty {
                var snapshot = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
                snapshot.appendSections([0])
                snapshot.appendItems(projection.rowIds, toSection: 0)
                if !projection.changedRows.isEmpty {
                    snapshot.reconfigureItems(projection.changedRows)
                }
                isApplyingRows = true
                if projection.isPrepend {
                    applyPrependPreservingOffset(snapshot: snapshot, dataSource: dataSource)
                } else {
                    CATransaction.begin()
                    CATransaction.setDisableActions(true)
                    dataSource.apply(snapshot, animatingDifferences: false)
                    CATransaction.commit()
                }
                isApplyingRows = false
            }

            if !projection.isEmpty {
                hasAppliedRows = true
            }

            if forceScroll {
                request(.jumpRequested)
            } else if projection.isPrepend {
                if anchor.state == .jumpingToBottom {
                    // The offset-preserving apply cancels the in-flight jump
                    // animation, so its completion callback never arrives;
                    // reconcile it like an animation end instead of stranding
                    // the anchor mid-jump.
                    request(.animationEnded)
                } else {
                    // Preserving the offset is preserving the reader's position,
                    // so the anchor must not move; only refresh its reports.
                    publishAnchorReports()
                }
            } else if projection.didAppendOrToggleWorking || liveGrew {
                request(.contentAppended)
            } else {
                request(.rowsReady)
            }
        }

        /// Toggles an inline work/tool disclosure while keeping the tapped
        /// row's top edge anchored in the viewport so it never jumps away from
        /// the reader's thumb.
        func toggleBlockExpansion(rowId: TranscriptRowID, itemId: String, key: String) {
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
            request(.readerToggledExpansion)

            var snapshot = dataSource.snapshot()
            guard snapshot.indexOfItem(rowId) != nil else { return }
            snapshot.reconfigureItems([rowId])

            isApplyingRows = true
            withProgrammaticScroll {
                CATransaction.begin()
                CATransaction.setDisableActions(true)
                dataSource.apply(snapshot, animatingDifferences: false)
                scrollHost.layoutNow()
                if let anchorInViewport,
                   let newIndexPath = dataSource.indexPath(for: rowId),
                   let newMinY = collectionView.layoutAttributesForItem(at: newIndexPath)?.frame.minY {
                    let minOffset = -scrollHost.adjustedTopInset
                    let maxOffset = max(
                        minOffset,
                        scrollHost.contentHeight - scrollHost.viewportHeight + scrollHost.adjustedBottomInset
                    )
                    let desiredOffset = min(maxOffset, max(minOffset, newMinY - anchorInViewport))
                    if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                        scrollHost.setOffsetY(desiredOffset, animated: false)
                    }
                }
                CATransaction.commit()
            }
            isApplyingRows = false

            // Refresh distance/near-bottom reports after the anchored resize.
            _ = anchor.handle(.didScroll, metrics: currentMetrics())
            publishAnchorReports()
        }

        // MARK: - Geometry and reader intent

        /// Single geometry hook from the collection view: viewport size,
        /// content height (including `0 -> non-zero`) or adjusted insets changed.
        func handleLayoutGeometryChanged() {
            guard scrollHost != nil, !isApplyingRows, !isApplyingPrepend else { return }
            request(.layoutGeometryChanged)
        }

        func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
            request(.jumpRequested)
            return false
        }

        func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
            request(.willBeginDragging)
        }

        func scrollViewWillEndDragging(
            _ scrollView: UIScrollView,
            withVelocity velocity: CGPoint,
            targetContentOffset: UnsafeMutablePointer<CGPoint>
        ) {
            request(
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
            guard !isApplyingRows, !isApplyingPrepend, !isPerformingProgrammaticScroll else {
                return
            }
            request(.didScroll)
        }

        func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
            guard !decelerate else { return }
            flushScheduledConvergence()
        }

        func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
            flushScheduledConvergence()
        }

        func scrollViewDidEndScrollingAnimation(_ scrollView: UIScrollView) {
            request(.animationEnded)
            flushScheduledConvergence()
        }

        // MARK: - Anchor execution

        private var lastRowIndex: Int? {
            rowIds.isEmpty ? nil : rowIds.count - 1
        }

        private func currentMetrics() -> TranscriptScrollMetrics {
            guard let scrollHost else { return .empty }
            return TranscriptScrollMetrics(
                viewportHeight: scrollHost.viewportHeight,
                contentHeight: scrollHost.contentHeight,
                adjustedTopInset: scrollHost.adjustedTopInset,
                adjustedBottomInset: scrollHost.adjustedBottomInset,
                contentOffsetY: scrollHost.contentOffsetY,
                isUserInteracting: scrollHost.isUserInteracting,
                hasRows: !rowIds.isEmpty
            )
        }

        private func request(_ event: TranscriptAnchorEvent) {
            perform(anchor.handle(event, metrics: currentMetrics()))
        }

        private func perform(_ request: TranscriptAnchorScrollRequest) {
            guard let scrollHost else { return }
            switch request {
            case .none:
                break
            case .convergeImmediately:
                convergeToBottomImmediately()
            case .scheduleConverge:
                scheduleBottomConvergence()
            case .animateToBottom:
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
            case .cancelProgrammaticScroll:
                withProgrammaticScroll { scrollHost.stopScrolling() }
            }
            publishAnchorReports()
        }

        /// Marks the scroll calls it wraps as programmatic, so their synchronous
        /// `scrollViewDidScroll` frames cannot be mistaken for reader intent.
        private func withProgrammaticScroll(_ body: () -> Void) {
            let wasPerformingProgrammaticScroll = isPerformingProgrammaticScroll
            isPerformingProgrammaticScroll = true
            defer { isPerformingProgrammaticScroll = wasPerformingProgrammaticScroll }
            body()
        }

        /// The only synchronous bottom anchor in the transcript. Guards against
        /// re-entering itself, because convergence can trigger a layout pass
        /// that samples geometry and asks to converge again.
        private func convergeToBottomImmediately() {
            guard let scrollHost, !isConverging, !isApplyingRows, !isApplyingPrepend else { return }
            isConverging = true
            withProgrammaticScroll {
                TranscriptBottomConvergence.convergeImmediately(
                    host: scrollHost,
                    lastRowIndex: lastRowIndex
                )
            }
            isConverging = false
        }

        /// Coalesces high-frequency streaming appends into one convergence on
        /// the next runloop, and re-checks that the reader is still at the
        /// bottom before moving anything.
        private func scheduleBottomConvergence() {
            guard !pendingConverge else { return }
            pendingConverge = true
            DispatchQueue.main.async { [weak self] in
                self?.flushScheduledConvergence()
            }
        }

        /// Honors a pending coalesced convergence once the viewport is free.
        ///
        /// A reader who takes over the gesture keeps the request pending instead
        /// of dropping it, and the gesture-end delegates flush it, so the last
        /// streaming growth is never lost behind an interaction guard.
        private func flushScheduledConvergence() {
            guard pendingConverge, let scrollHost else { return }
            guard anchor.state == .pinnedToBottom, !scrollHost.isUserInteracting else { return }
            pendingConverge = false
            convergeToBottomImmediately()
            publishAnchorReports()
        }

        private func resetSession() {
            builder.reset()
            rowsById.removeAll()
            rowIds = []
            hasAppliedRows = false
            lastConversationRevision = nil
            lastReasoningVisible = nil
            lastShowsWorking = false
            lastIsRunning = false
            lastLiveLength = 0
            pendingConverge = false
            _ = perform(anchor.handle(.reset, metrics: .empty))
        }

        /// Applies a snapshot that prepends older history without moving the
        /// visible content: the content grows above the viewport, so the reader's
        /// offset shifts by exactly the growth.
        func applyPrependPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>
        ) {
            guard let scrollHost else { return }
            let oldHeight = scrollHost.contentHeight
            let oldOffsetY = scrollHost.contentOffsetY
            isApplyingPrepend = true
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            dataSource.apply(snapshot, animatingDifferences: false)
            scrollHost.layoutNow()
            let delta = scrollHost.contentHeight - oldHeight
            if delta > 0 {
                scrollHost.setOffsetY(oldOffsetY + delta, animated: false)
            }
            CATransaction.commit()
            isApplyingPrepend = false
        }

        // MARK: - SwiftUI reports

        /// Publishes the anchor's reports to SwiftUI.
        ///
        /// A frame can carry several samples (a drag frame that flips the button,
        /// then a jump that flips it back). Capturing the value at scheduling time
        /// would let the earlier, stale sample win once the block ran, because the
        /// dedupe check would have already seen the old binding value. So one
        /// delivery per frame reads the anchor at delivery time instead.
        private func publishAnchorReports() {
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
