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
        private var awaitingInitialReveal = false
        private var didNotifyInitialLayoutReady = false
        private var onInitialLayoutReady: (() -> Void)?
        private var isApplyingOffsetPreserving = false
        private var isPerformingProgrammaticScroll = false
        private var isAnimatingKeyboard = false
        private var isPrefetchingOlderHistory = false
        private var reportScheduled = false
        private var keyboardObserver: NSObjectProtocol?

        deinit {
            if let keyboardObserver {
                NotificationCenter.default.removeObserver(keyboardObserver)
            }
        }

        init(
            bridge: AppStateBridge,
            hostId: String,
            sessionId: String,
            isNearBottom: Binding<Bool>,
            hasUnreadBelow: Binding<Bool>,
            onInitialLayoutReady: (() -> Void)? = nil
        ) {
            self.bridge = bridge
            self.hostId = hostId
            self.sessionId = sessionId
            self.isNearBottomBinding = isNearBottom
            self.hasUnreadBelowBinding = hasUnreadBelow
            self.onInitialLayoutReady = onInitialLayoutReady
        }

        func configure(
            collectionView: TranscriptUIKitCollectionView,
            scrollHost: (any TranscriptScrollHost)? = nil
        ) {
            self.collectionView = collectionView
            self.scrollHost = scrollHost ?? collectionView
            registerKeyboardObserver()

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
            scrollToBottomTrigger: Int,
            onInitialLayoutReady: (() -> Void)? = nil
        ) {
            guard collectionView != nil, let dataSource else { return }

            let sessionChanged = self.hostId != hostId || self.sessionId != sessionId
            self.bridge = bridge
            self.reasoningVisible = reasoningVisible
            self.hostId = hostId
            self.sessionId = sessionId
            if let onInitialLayoutReady {
                self.onInitialLayoutReady = onInitialLayoutReady
            }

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
            // Only real growth is a bottom append. Trimmed/cleared live
            // reasoning is a removal, not unread content below the reader.
            let liveGrew = liveLength > lastLiveLength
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

            let reasoningChanged = lastReasoningVisible != reasoningVisible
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
            let tailGrew = projection.didAppendOrToggleWorking || liveGrew

            // A reasoning toggle can remove a middle work-only row or shrink
            // folded work in a row above the reader without changing the head
            // row or prepending anything. Reasoning changes use the general
            // surviving-anchor policy; other updates keep prepend/head-trim.
            let preserveReaderAnchor = reasoningChanged
                && !forceScroll
                && anchor.state == .readingHistory

            let currentIds = dataSource.snapshot().itemIdentifiers
            if currentIds != projection.rowIds || !projection.changedRows.isEmpty {
                var snapshot = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
                snapshot.appendSections([0])
                snapshot.appendItems(projection.rowIds, toSection: 0)
                if !projection.changedRows.isEmpty {
                    snapshot.reconfigureItems(projection.changedRows)
                }
                if preserveReaderAnchor {
                    applyReaderAnchorPreservingOffset(snapshot: snapshot, dataSource: dataSource)
                } else if projection.isPrepend {
                    applyPrependPreservingOffset(snapshot: snapshot, dataSource: dataSource)
                } else if projection.isHeadTrim {
                    applyHeadTrimPreservingOffset(
                        snapshot: snapshot,
                        dataSource: dataSource,
                        hasTailAppend: tailGrew
                    )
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
            } else if projection.isHeadTrim {
                if anchor.state == .jumpingToBottom {
                    // Like a prepend, shifting the offset cancels the in-flight
                    // jump; reconcile instead of waiting for its callback.
                    request(.animationEnded)
                } else if tailGrew {
                    request(.contentAppended)
                } else {
                    // rowsReady re-pins a pinned anchor, refreshes a reading
                    // anchor's distance, and finishes an initial layout.
                    request(.rowsReady, allowImmediate: true)
                }
            } else if tailGrew {
                request(.contentAppended, allowImmediate: wasAwaitingInitialLayout)
            } else {
                request(.rowsReady, allowImmediate: true)
            }

            if !rowIds.isEmpty, anchor.state == .awaitingInitialLayout {
                awaitingInitialReveal = true
                collectionView?.alpha = 0
                // Ensure a deferred reveal check runs even if geometry sampling
                // already observed the viewport size before rows arrived.
                scheduleBottomConvergence()
            } else {
                // Readiness is about the transcript surface being laid out, not
                // about how many rows the current projection exposes. A turn
                // whose only content is hidden reasoning projects zero rows, and
                // `ConversationView` would otherwise keep its loading indicator
                // up and hide the composer forever because it gates the composer
                // on this one-shot callback.
                revealAfterInitialPin(deferCallback: true)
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

            withProgrammaticScroll {
                UIView.performWithoutAnimation {
                    CATransaction.begin()
                    CATransaction.setDisableActions(true)
                    dataSource.apply(snapshot, animatingDifferences: false)
                    scrollHost.layoutNow()
                    if let anchorInViewport,
                       let newIndexPath = dataSource.indexPath(for: rowId),
                       let newMinY = collectionView.layoutAttributesForItem(at: newIndexPath)?.frame.minY {
                        let desiredOffset = clampedOffsetY(newMinY - anchorInViewport, for: scrollHost)
                        if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                            scrollHost.setOffsetY(desiredOffset, animated: false)
                        }
                    }
                    CATransaction.commit()
                }
            }

            // Refresh distance/near-bottom reports after the anchored resize.
            _ = anchor.handle(.didScroll, metrics: currentMetrics())
            publishAnchorReports()
        }

        // MARK: - Geometry and reader intent

        /// Single geometry hook from the collection view: viewport size,
        /// content height (including `0 -> non-zero`) or adjusted insets changed.
        func handleLayoutGeometryChanged() {
            guard let scrollHost, !isApplyingOffsetPreserving else { return }
            if isAnimatingKeyboard {
                if anchor.state == .pinnedToBottom, !scrollHost.isUserInteracting {
                    withProgrammaticScroll {
                        scrollHost.setOffsetY(scrollHost.bottomOffsetY, animated: false)
                    }
                }
                return
            }
            request(.layoutGeometryChanged)
        }

        func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
            request(.jumpRequested)
            return false
        }

        func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
            revealAfterInitialPin()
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
            guard !isApplyingOffsetPreserving, !isPerformingProgrammaticScroll else {
                return
            }
            request(.didScroll)
            maybePrefetchOlderHistory()
        }

        /// Automatically loads the previous history page when the reader
        /// scrolls near the top (or pulls down at the top of a short list),
        /// eliminating the need to tap "Load earlier" manually.
        private func maybePrefetchOlderHistory() {
            guard !isPrefetchingOlderHistory,
                  let scrollHost,
                  let history = bridge.conversation?.history,
                  history.canLoadOlder,
                  !history.loading,
                  history.error == nil,
                  !(bridge.conversation?.timeline.isEmpty ?? true)
            else { return }
            let distanceFromTop = scrollHost.contentOffsetY + scrollHost.adjustedTopInset
            let readerAtTop = anchor.state == .readingHistory
                || (scrollHost.isUserInteracting && distanceFromTop <= 0)
            guard readerAtTop, distanceFromTop <= 240 else { return }
            isPrefetchingOlderHistory = true
            let bridge = self.bridge
            Task { @MainActor [weak self] in
                await bridge.loadOlderHistory()
                self?.isPrefetchingOlderHistory = false
            }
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

        private func request(_ event: TranscriptAnchorEvent, allowImmediate: Bool = false) {
            perform(anchor.handle(event, metrics: currentMetrics()), allowImmediate: allowImmediate)
        }

        private func perform(_ request: TranscriptAnchorScrollRequest, allowImmediate: Bool = false) {
            guard let scrollHost else { return }
            switch request {
            case .none:
                break
            case .convergeImmediately:
                if allowImmediate {
                    pendingConverge = false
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

        /// Coalesces geometry changes and streaming appends into one post-layout
        /// convergence pass on the main queue.
        private func scheduleBottomConvergence() {
            guard !pendingConverge else { return }
            pendingConverge = true
            // Schedule on the main RunLoop common modes rather than
            // `DispatchQueue.main.async` so deferred post-layout convergence
            // runs reliably both in live UIKit passes and inside synchronous
            // RunLoop-pumped renders (such as snapshot tests).
            RunLoop.main.perform(inModes: [.common]) { [weak self] in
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
            guard anchor.state == .pinnedToBottom, !scrollHost.isUserInteracting else {
                // Reset `pendingConverge` while still awaiting initial layout
                // so a later geometry change can schedule the real convergence
                // and reveal instead of being dropped by the coalesce guard.
                if anchor.state == .awaitingInitialLayout {
                    pendingConverge = false
                    if awaitingInitialReveal, scrollHost.viewportHeight > 0 {
                        revealAfterInitialPin()
                    }
                }
                return
            }
            pendingConverge = false
            withProgrammaticScroll {
                TranscriptBottomConvergence.convergeImmediately(
                    host: scrollHost,
                    lastRowIndex: lastRowIndex
                )
            }
            revealAfterInitialPin()
            publishAnchorReports()
        }

        private func revealAfterInitialPin(deferCallback: Bool = false) {
            if awaitingInitialReveal {
                awaitingInitialReveal = false
                UIView.performWithoutAnimation {
                    collectionView?.alpha = 1
                }
            }
            guard !didNotifyInitialLayoutReady, let callback = onInitialLayoutReady else { return }
            didNotifyInitialLayoutReady = true
            if deferCallback {
                RunLoop.main.perform(inModes: [.common]) {
                    callback()
                }
            } else {
                callback()
            }
        }

        // MARK: - Keyboard sync

        private func registerKeyboardObserver() {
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
            guard let collectionView,
                  let scrollHost,
                  let payload = KeyboardFramePayload(notification: notification)
            else { return }
            let screenBounds = collectionView.window?.screen.bounds ?? UIScreen.main.bounds
            let shouldFollow = anchor.state == .pinnedToBottom && !scrollHost.isUserInteracting
            collectionView.updateKeyboardFrame(payload.endFrame, screenBounds: screenBounds)
            guard shouldFollow else { return }
            pendingConverge = false
            if payload.duration > 0 {
                isAnimatingKeyboard = true
                UIView.animate(
                    withDuration: payload.duration,
                    delay: 0,
                    options: [payload.animationOptions, .beginFromCurrentState]
                ) {
                    self.withProgrammaticScroll {
                        scrollHost.layoutNow()
                        scrollHost.setOffsetY(scrollHost.bottomOffsetY, animated: false)
                    }
                } completion: { [weak self] _ in
                    guard let self else { return }
                    self.isAnimatingKeyboard = false
                    if self.anchor.state == .pinnedToBottom,
                       !scrollHost.isUserInteracting,
                       scrollHost.distanceFromBottom > TranscriptScrollAnchor.convergedThreshold {
                        self.scheduleBottomConvergence()
                    }
                    self.publishAnchorReports()
                }
            } else {
                withProgrammaticScroll {
                    scrollHost.layoutNow()
                    scrollHost.setOffsetY(scrollHost.bottomOffsetY, animated: false)
                }
                publishAnchorReports()
            }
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
            awaitingInitialReveal = false
            didNotifyInitialLayoutReady = false
            collectionView?.alpha = 1
            lastLiveLength = 0
            pendingConverge = false
            isPrefetchingOlderHistory = false
            _ = perform(anchor.handle(.reset, metrics: .empty))
        }

        /// Applies a snapshot that prepends older history without moving the
        /// visible content: anchors to the first surviving visible message row
        /// (excluding `.historyHeader`, which stays at index 0 above the new
        /// rows) and settles its viewport position in two passes so estimated
        /// heights on prepended cells cannot scramble the reader's position.
        func applyPrependPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>
        ) {
            guard let scrollHost else { return }
            let oldHeight = scrollHost.contentHeight
            let oldOffsetY = scrollHost.contentOffsetY
            let oldRowIds = dataSource.snapshot().itemIdentifiers
            let survivingMessageIds = Set(snapshot.itemIdentifiers.filter { rowId in
                if case .message = rowId { return true }
                return false
            })
            let anchor = TranscriptVisibleRowAnchor.select(
                oldRowIds: oldRowIds,
                survivingRowIds: survivingMessageIds,
                oldOffsetY: oldOffsetY
            ) { rowId in
                dataSource.indexPath(for: rowId).flatMap { indexPath in
                    self.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
                }
            }
            if scrollHost.isDecelerating {
                scrollHost.stopScrolling()
            }
            isApplyingOffsetPreserving = true
            UIView.performWithoutAnimation {
                CATransaction.begin()
                CATransaction.setDisableActions(true)
                dataSource.apply(snapshot, animatingDifferences: false)
                scrollHost.layoutNow()
                if let anchorRowId = anchor?.rowId,
                   let anchorInViewport = anchor?.inViewport,
                   let collectionView,
                   let newIndexPath = dataSource.indexPath(for: anchorRowId) {
                    // Bring the anchor row into the layout window first so its
                    // frame reflects measured heights rather than estimates.
                    collectionView.scrollToItem(at: newIndexPath, at: .top, animated: false)
                    scrollHost.layoutNow()
                    for _ in 0..<2 {
                        guard let newMinY = collectionView
                            .layoutAttributesForItem(at: newIndexPath)?
                            .frame.minY
                        else { break }
                        let desiredOffset = clampedOffsetY(newMinY - anchorInViewport, for: scrollHost)
                        if abs(desiredOffset - scrollHost.contentOffsetY) <= 0.5 {
                            break
                        }
                        scrollHost.setOffsetY(desiredOffset, animated: false)
                        scrollHost.layoutNow()
                    }
                } else {
                    let delta = scrollHost.contentHeight - oldHeight
                    if delta > 0 {
                        scrollHost.setOffsetY(oldOffsetY + delta, animated: false)
                    }
                }
                CATransaction.commit()
            }
            isApplyingOffsetPreserving = false
        }

        /// Applies a snapshot whose oldest rows or folded leading work left.
        ///
        /// The anchor is the first surviving row visible at the old offset,
        /// reusing the reader-anchor selector; only when none is visible does
        /// it fall back to the first surviving message row. When that fallback
        /// also has no layout geometry and the tail grew in the same update,
        /// the two phases are applied separately so the fallback offset absorbs
        /// only the head trim and never the appended height.
        func applyHeadTrimPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>,
            hasTailAppend: Bool = false
        ) {
            guard let scrollHost else { return }
            let oldOffsetY = scrollHost.contentOffsetY
            let oldRowIds = dataSource.snapshot().itemIdentifiers
            let oldIds = Set(oldRowIds)
            let newRowIds = snapshot.itemIdentifiers
            let oldFrame: (TranscriptRowID) -> CGRect? = { rowId in
                dataSource.indexPath(for: rowId).flatMap { indexPath in
                    self.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
                }
            }
            let anchor = TranscriptHeadTrimAnchor.select(
                oldRowIds: oldRowIds,
                newRowIds: newRowIds,
                oldOffsetY: oldOffsetY,
                frame: oldFrame
            )
            if hasTailAppend, anchor?.inViewport == nil {
                let appendedTailIds = trailingNewRowIds(in: newRowIds, oldIds: oldIds)
                if !appendedTailIds.isEmpty {
                    applyHeadTrimWithSeparateTail(
                        snapshot: snapshot,
                        dataSource: dataSource,
                        appendedTailIds: appendedTailIds
                    )
                    return
                }
            }
            applyAnchorPreservingOffset(
                snapshot: snapshot,
                dataSource: dataSource,
                anchorRowId: anchor?.rowId,
                anchorInViewport: anchor?.inViewport,
                fallbackDelta: hasTailAppend ? 0 : nil
            )
        }

        /// Row ids appended at the tail of `newRowIds` that did not exist in
        /// the old snapshot; used to isolate head growth from tail growth.
        private func trailingNewRowIds(
            in newRowIds: [TranscriptRowID],
            oldIds: Set<TranscriptRowID>
        ) -> Set<TranscriptRowID> {
            var appended: Set<TranscriptRowID> = []
            for rowId in newRowIds.reversed() {
                if oldIds.contains(rowId) { break }
                appended.insert(rowId)
            }
            return appended
        }

        /// Fallback for a head trim whose anchor row has no layout geometry
        /// and whose tail also appended rows. Applying the head-only snapshot
        /// first measures the trim shift without the tail height; the full
        /// snapshot then adds the tail below the preserved reader offset.
        private func applyHeadTrimWithSeparateTail(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>,
            appendedTailIds: Set<TranscriptRowID>
        ) {
            guard let scrollHost else { return }
            let oldHeight = scrollHost.contentHeight
            let oldOffsetY = scrollHost.contentOffsetY
            let headOnly = headOnlySnapshot(snapshot, removing: appendedTailIds)
            isApplyingOffsetPreserving = true
            UIView.performWithoutAnimation {
                CATransaction.begin()
                CATransaction.setDisableActions(true)
                dataSource.apply(headOnly, animatingDifferences: false)
                scrollHost.layoutNow()
                let headOnlyDelta = scrollHost.contentHeight - oldHeight
                dataSource.apply(snapshot, animatingDifferences: false)
                scrollHost.layoutNow()
                let desiredOffset = clampedOffsetY(oldOffsetY + headOnlyDelta, for: scrollHost)
                if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                    scrollHost.setOffsetY(desiredOffset, animated: false)
                }
                CATransaction.commit()
            }
            isApplyingOffsetPreserving = false
        }

        private func headOnlySnapshot(
            _ snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            removing appendedTailIds: Set<TranscriptRowID>
        ) -> NSDiffableDataSourceSnapshot<Int, TranscriptRowID> {
            var headOnly = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
            headOnly.appendSections([0])
            let kept = snapshot.itemIdentifiers.filter { !appendedTailIds.contains($0) }
            headOnly.appendItems(kept, toSection: 0)
            let keptIds = Set(kept)
            let reconfigure = snapshot.reconfiguredItemIdentifiers.filter { keptIds.contains($0) }
            if !reconfigure.isEmpty {
                headOnly.reconfigureItems(reconfigure)
            }
            return headOnly
        }

        /// Applies a snapshot whose rows above the reader changed while
        /// `readingHistory` without being a prepend or head trim: reasoning
        /// visibility can remove a middle work-only row or shrink folded work
        /// in a surviving row. This selects the first surviving row that was
        /// visible at the old offset; `applyAnchorPreservingOffset` keeps its
        /// previous viewport position so the reader's place absorbs the change.
        func applyReaderAnchorPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>
        ) {
            guard let scrollHost else { return }
            let oldOffsetY = scrollHost.contentOffsetY
            let newIds = Set(snapshot.itemIdentifiers)
            let oldIds = dataSource.snapshot().itemIdentifiers
            let anchor = TranscriptVisibleRowAnchor.select(
                oldRowIds: oldIds,
                survivingRowIds: newIds,
                oldOffsetY: oldOffsetY
            ) { rowId in
                dataSource.indexPath(for: rowId).flatMap { indexPath in
                    self.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
                }
            }
            applyAnchorPreservingOffset(
                snapshot: snapshot,
                dataSource: dataSource,
                anchorRowId: anchor?.rowId,
                anchorInViewport: anchor?.inViewport
            )
        }

        /// Applies a snapshot and keeps the caller's chosen anchor row at its
        /// previous viewport position. Callers select the anchor; this owns
        /// the apply, layout, clamp, and fallback semantics shared by head
        /// trims and reasoning-toggle anchor preservation.
        private func applyAnchorPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>,
            anchorRowId: TranscriptRowID?,
            anchorInViewport: CGFloat?,
            fallbackDelta: CGFloat? = nil
        ) {
            guard let scrollHost else { return }
            let oldHeight = scrollHost.contentHeight
            let oldOffsetY = scrollHost.contentOffsetY
            isApplyingOffsetPreserving = true
            UIView.performWithoutAnimation {
                CATransaction.begin()
                CATransaction.setDisableActions(true)
                dataSource.apply(snapshot, animatingDifferences: false)
                scrollHost.layoutNow()
                let newAnchorMinY: CGFloat? = anchorRowId.flatMap { rowId in
                    dataSource.indexPath(for: rowId).flatMap { indexPath in
                        collectionView?.layoutAttributesForItem(at: indexPath)
                            .map(\.frame.minY)
                    }
                }

                let desiredOffset = clampedOffsetY(
                    TranscriptOffsetPreservation.offset(
                        oldOffset: oldOffsetY,
                        contentDelta: scrollHost.contentHeight - oldHeight,
                        anchorInViewport: anchorInViewport,
                        newAnchorMinY: newAnchorMinY,
                        minOffset: -scrollHost.adjustedTopInset,
                        maxOffset: scrollHost.bottomOffsetY,
                        fallbackDelta: fallbackDelta
                    ),
                    for: scrollHost
                )
                if abs(desiredOffset - scrollHost.contentOffsetY) > 0.5 {
                    scrollHost.setOffsetY(desiredOffset, animated: false)
                }
                CATransaction.commit()
            }
            isApplyingOffsetPreserving = false
        }

        private func clampedOffsetY(_ desired: CGFloat, for scrollHost: any TranscriptScrollHost) -> CGFloat {
            let minOffset = -scrollHost.adjustedTopInset
            let maxOffset = scrollHost.bottomOffsetY
            return min(maxOffset, max(minOffset, desired))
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
