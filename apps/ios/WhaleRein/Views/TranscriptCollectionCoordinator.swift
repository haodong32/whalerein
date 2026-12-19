// Coordinator for TranscriptCollectionView: diffing, targeted cell
// reconfiguration, zero-jump older-history prepend, and smooth bottom pinning.

import SwiftUI
import UIKit
import WhaleReinMobile

/// Visibility rule for the older-history header. A capped window still needs
/// its explanation row even when no older page is currently fetchable.
enum TranscriptHistoryHeaderVisibility {
    static func shows(history: HistoryView?, timelineIsEmpty: Bool) -> Bool {
        guard let history, !timelineIsEmpty else { return false }
        return history.loading
            || history.error != nil
            || history.hasMore
            || history.windowCapped
    }
}

extension TranscriptCollectionView {
    @MainActor
    final class Coordinator: NSObject, UICollectionViewDelegate {
        private var bridge: AppStateBridge
        private var hostId: String
        private var sessionId: String
        private var reasoningVisible = false
        private var isNearBottomBinding: Binding<Bool>
        private var hasUnreadBelowBinding: Binding<Bool>

        private weak var collectionView: TranscriptUIKitCollectionView?
        private var dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>?

        private var itemsById: [String: TimelineItem] = [:]
        private var showsTimeDividerById: [String: Bool] = [:]
        private var isTurnEndById: [String: Bool] = [:]
        private var isActiveWorkStepById: [String: Bool] = [:]
        private var precedingWorkBlocksById: [String: [TimelineBlock]] = [:]
        private var messageFingerprints: [String: TranscriptMessageFingerprint] = [:]
        private var lastHistoryFingerprint: TranscriptHistoryFingerprint?
        private var lastFirstMessageId: String?
        private var lastMessageIds: [String] = []
        private var lastConversationRevision: UInt64?
        private var lastReasoningVisible: Bool?
        private var lastShowsWorking = false
        private var lastIsRunning = false
        private var lastScrollTrigger = 0
        private var lastLiveLength = 0
        private var didInitialScrollToBottom = false
        private(set) var isPinnedToBottom = true
        private var isApplyingUpdate = false
        private var pendingBottomPin = false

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

        func configure(collectionView: TranscriptUIKitCollectionView) {
            self.collectionView = collectionView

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
                guard let self, let item = self.itemsById[itemId] else { return }
                cell.backgroundConfiguration = .clear()
                let bridge = self.bridge
                let reasoningVisible = self.reasoningVisible
                let hostId = self.hostId
                let sessionId = self.sessionId
                let showsTimeDivider = self.showsTimeDividerById[itemId] ?? false
                let isTurnEnd = self.isTurnEndById[itemId] ?? false
                let isActiveWorkStep = self.isActiveWorkStepById[itemId] ?? false
                let precedingWorkBlocks = self.precedingWorkBlocksById[itemId] ?? []
                cell.contentConfiguration = UIHostingConfiguration {
                    MessageRowView(
                        bridge: bridge,
                        item: item,
                        reasoningVisible: reasoningVisible,
                        hostId: hostId,
                        sessionId: sessionId,
                        showsTimeDivider: showsTimeDivider,
                        isTurnEnd: isTurnEnd,
                        isActiveWorkStep: isActiveWorkStep,
                        precedingWorkBlocks: precedingWorkBlocks
                    )
                    .id(item.id)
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
            guard let collectionView, let dataSource else { return }

            let sessionChanged = self.hostId != hostId || self.sessionId != sessionId
            self.bridge = bridge
            self.reasoningVisible = reasoningVisible
            self.hostId = hostId
            self.sessionId = sessionId

            if sessionChanged {
                resetSessionState()
            }

            let conversation = bridge.conversation
            let isLive = conversation?.availability == .live
            let isRunning = bridge.isConversationRunning
            let showsWorking = isLive && (!bridge.live.isEmpty || conversation?.working == true)
            let forceScroll = scrollToBottomTrigger != lastScrollTrigger
            lastScrollTrigger = scrollToBottomTrigger

            let liveLength = bridge.live.text.count + bridge.live.reasoning.count + bridge.live.tools.count
            let liveGrew = liveLength != lastLiveLength && liveLength > 0
            lastLiveLength = liveLength

            // O(1) fast path during high-frequency live streaming: when Core's
            // conversation revision and presentation flags are unchanged, skip
            // timeline scanning and DiffableDataSource work completely.
            if !sessionChanged,
               didInitialScrollToBottom,
               conversation?.revision == lastConversationRevision,
               reasoningVisible == lastReasoningVisible,
               showsWorking == lastShowsWorking,
               isRunning == lastIsRunning {
                if forceScroll {
                    isPinnedToBottom = true
                    reportNearBottom(true)
                    reportUnreadBelow(false)
                    pinToBottom(animated: true)
                } else if isPinnedToBottom && liveGrew {
                    scheduleBottomPin()
                } else if !isPinnedToBottom && liveGrew {
                    reportUnreadBelow(true)
                }
                return
            }

            lastConversationRevision = conversation?.revision
            lastReasoningVisible = reasoningVisible
            lastShowsWorking = showsWorking
            lastIsRunning = isRunning

            let timeline = conversation?.timeline ?? []
            let history = conversation?.history
            let showsHeader = TranscriptHistoryHeaderVisibility.shows(
                history: history,
                timelineIsEmpty: timeline.isEmpty
            )

            var nextItemsById: [String: TimelineItem] = Dictionary(minimumCapacity: timeline.count)
            var nextShowsTimeDivider: [String: Bool] = Dictionary(minimumCapacity: timeline.count)
            var nextIsTurnEnd: [String: Bool] = Dictionary(minimumCapacity: timeline.count)
            var nextIsActiveWorkStep: [String: Bool] = Dictionary(minimumCapacity: timeline.count)
            var nextPrecedingWork: [String: [TimelineBlock]] = Dictionary(minimumCapacity: timeline.count)
            var nextMessageIds: [String] = []
            nextMessageIds.reserveCapacity(timeline.count)
            var changedRows: [TranscriptRowID] = []

            let timeDividerGapMs: Int64 = 5 * 60 * 1000
            var previousTimestamp: Int64?

            func isWorkOnly(_ item: TimelineItem) -> Bool {
                if item.role == .tool { return !item.blocks.isEmpty }
                guard item.role == .assistant, !item.blocks.isEmpty else { return false }
                return item.blocks.allSatisfy { block in
                    switch block.payload {
                    case .reasoning, .tool: true
                    default: false
                    }
                }
            }

            func workBlocks(of item: TimelineItem) -> [TimelineBlock] {
                item.blocks.filter { block in
                    switch block.payload {
                    case .reasoning, .tool: true
                    default: false
                    }
                }
            }

            // Build display entries: while a turn is actively running at the tail,
            // show each work-only step live; once a final assistant reply arrives
            // or the turn completes, fold consecutive work-only steps into one
            // collapsed disclosure on the final assistant row (Codex style).
            struct DisplayEntry {
                let item: TimelineItem
                let isActiveWorkStep: Bool
                let precedingWork: [TimelineBlock]
            }
            var entries: [DisplayEntry] = []
            entries.reserveCapacity(timeline.count)
            var idx = 0
            while idx < timeline.count {
                if isWorkOnly(timeline[idx]) {
                    var end = idx
                    while end < timeline.count && isWorkOnly(timeline[end]) {
                        end += 1
                    }
                    let atRunningTail = end == timeline.count && isRunning
                    if atRunningTail {
                        for k in idx..<end {
                            entries.append(DisplayEntry(
                                item: timeline[k],
                                isActiveWorkStep: true,
                                precedingWork: []
                            ))
                        }
                        idx = end
                    } else if end < timeline.count && timeline[end].role == .assistant {
                        let folded = timeline[idx..<end].flatMap(workBlocks(of:))
                        entries.append(DisplayEntry(
                            item: timeline[end],
                            isActiveWorkStep: false,
                            precedingWork: folded
                        ))
                        idx = end + 1
                    } else {
                        let folded = timeline[idx..<(end - 1)].flatMap(workBlocks(of:))
                        entries.append(DisplayEntry(
                            item: timeline[end - 1],
                            isActiveWorkStep: false,
                            precedingWork: folded
                        ))
                        idx = end
                    }
                } else {
                    entries.append(DisplayEntry(
                        item: timeline[idx],
                        isActiveWorkStep: false,
                        precedingWork: []
                    ))
                    idx += 1
                }
            }

            for (entryIndex, entry) in entries.enumerated() {
                let item = entry.item
                nextItemsById[item.id] = item
                nextMessageIds.append(item.id)
                nextIsActiveWorkStep[item.id] = entry.isActiveWorkStep
                nextPrecedingWork[item.id] = entry.precedingWork

                let showsDivider: Bool
                if item.authoredAtUnixMs > 0 {
                    if let prev = previousTimestamp {
                        showsDivider = (item.authoredAtUnixMs - prev) >= timeDividerGapMs
                    } else {
                        showsDivider = true
                    }
                    previousTimestamp = item.authoredAtUnixMs
                } else {
                    showsDivider = false
                }
                nextShowsTimeDivider[item.id] = showsDivider

                let isTurnEnd: Bool
                if item.role == .assistant && item.state == .committed && !entry.isActiveWorkStep {
                    let nextRole = entries[(entryIndex + 1)...].first?.item.role
                    if let nextRole {
                        isTurnEnd = nextRole == .user
                    } else {
                        isTurnEnd = !isRunning && bridge.live.isEmpty
                    }
                } else {
                    isTurnEnd = false
                }
                nextIsTurnEnd[item.id] = isTurnEnd

                let fp = TranscriptMessageFingerprint(
                    item: item,
                    reasoningVisible: reasoningVisible,
                    showsTimeDivider: showsDivider,
                    isTurnEnd: isTurnEnd,
                    isActiveWorkStep: entry.isActiveWorkStep,
                    precedingWork: entry.precedingWork
                )
                if let previous = messageFingerprints[item.id], previous != fp {
                    changedRows.append(.message(item.id))
                }
                messageFingerprints[item.id] = fp
            }
            itemsById = nextItemsById
            showsTimeDividerById = nextShowsTimeDivider
            isTurnEndById = nextIsTurnEnd
            isActiveWorkStepById = nextIsActiveWorkStep
            precedingWorkBlocksById = nextPrecedingWork

            let historyFp = showsHeader ? TranscriptHistoryFingerprint(history: history) : nil
            if showsHeader, let prev = lastHistoryFingerprint, prev != historyFp {
                changedRows.append(.historyHeader)
            }
            lastHistoryFingerprint = historyFp

            var rowIds: [TranscriptRowID] = []
            rowIds.reserveCapacity(nextMessageIds.count + 2)
            if showsHeader { rowIds.append(.historyHeader) }
            for id in nextMessageIds { rowIds.append(.message(id)) }
            if showsWorking { rowIds.append(.working) }

            let newFirstMessageId = nextMessageIds.first
            let isPrepend = !sessionChanged
                && didInitialScrollToBottom
                && lastFirstMessageId != nil
                && newFirstMessageId != lastFirstMessageId
                && nextMessageIds.contains(lastFirstMessageId!)
            let didAppendOrToggleWorking = nextMessageIds.last != lastMessageIds.last
                || (showsWorking && dataSource.indexPath(for: .working) == nil)

            let currentIds = dataSource.snapshot().itemIdentifiers
            if currentIds != rowIds || !changedRows.isEmpty {
                var snapshot = NSDiffableDataSourceSnapshot<Int, TranscriptRowID>()
                snapshot.appendSections([0])
                snapshot.appendItems(rowIds, toSection: 0)
                if !changedRows.isEmpty {
                    let existing = Set(rowIds)
                    let valid = changedRows.filter { existing.contains($0) && currentIds.contains($0) }
                    if !valid.isEmpty {
                        snapshot.reconfigureItems(valid)
                    }
                }
                isApplyingUpdate = true
                if isPrepend {
                    applyPrependPreservingOffset(snapshot: snapshot, in: collectionView, dataSource: dataSource)
                } else {
                    CATransaction.begin()
                    CATransaction.setDisableActions(true)
                    dataSource.apply(snapshot, animatingDifferences: false)
                    CATransaction.commit()
                }
                isApplyingUpdate = false
            }

            lastFirstMessageId = newFirstMessageId
            lastMessageIds = nextMessageIds

            if !didInitialScrollToBottom && !rowIds.isEmpty {
                didInitialScrollToBottom = true
                isPinnedToBottom = true
                reportNearBottom(true)
                reportUnreadBelow(false)
                scrollToBottomInitial()
            } else if forceScroll {
                isPinnedToBottom = true
                reportNearBottom(true)
                reportUnreadBelow(false)
                pinToBottom(animated: true)
            } else if isPinnedToBottom && !isPrepend && (didAppendOrToggleWorking || liveGrew) {
                scheduleBottomPin()
            } else if !isPinnedToBottom && !isPrepend && (didAppendOrToggleWorking || liveGrew) {
                reportUnreadBelow(true)
            }
        }

        private func resetSessionState() {
            didInitialScrollToBottom = false
            isPinnedToBottom = true
            lastFirstMessageId = nil
            lastMessageIds = []
            lastConversationRevision = nil
            lastReasoningVisible = nil
            lastShowsWorking = false
            lastIsRunning = false
            itemsById.removeAll()
            showsTimeDividerById.removeAll()
            isTurnEndById.removeAll()
            isActiveWorkStepById.removeAll()
            precedingWorkBlocksById.removeAll()
            messageFingerprints.removeAll()
            lastHistoryFingerprint = nil
            lastLiveLength = 0
            reportNearBottom(true)
            reportUnreadBelow(false)
        }

        private func applyPrependPreservingOffset(
            snapshot: NSDiffableDataSourceSnapshot<Int, TranscriptRowID>,
            in collectionView: UICollectionView,
            dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>
        ) {
            let oldHeight = collectionView.contentSize.height
            let oldOffsetY = collectionView.contentOffset.y
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            dataSource.apply(snapshot, animatingDifferences: false)
            collectionView.layoutIfNeeded()
            let delta = collectionView.contentSize.height - oldHeight
            if delta > 0 {
                collectionView.setContentOffset(
                    CGPoint(x: collectionView.contentOffset.x, y: oldOffsetY + delta),
                    animated: false
                )
            }
            CATransaction.commit()
        }

        func handleBoundsChange() {
            guard !isApplyingUpdate, didInitialScrollToBottom, isPinnedToBottom,
                  let collectionView,
                  !collectionView.isDragging, !collectionView.isDecelerating, !collectionView.isTracking
            else { return }
            pinToBottom(animated: false)
        }

        func handleContentHeightGrew() {
            guard !isApplyingUpdate, didInitialScrollToBottom, isPinnedToBottom,
                  lastShowsWorking || lastIsRunning,
                  let collectionView,
                  !collectionView.isDragging, !collectionView.isDecelerating, !collectionView.isTracking
            else { return }
            pinToBottom(animated: false)
        }

        private func scheduleBottomPin() {
            guard !pendingBottomPin else { return }
            pendingBottomPin = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.pendingBottomPin = false
                guard self.isPinnedToBottom else { return }
                self.pinToBottom(animated: false)
            }
        }

        private func scrollToBottomInitial() {
            guard let collectionView, let dataSource else { return }
            let count = dataSource.snapshot().numberOfItems
            guard count > 0 else { return }
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            collectionView.layoutIfNeeded()
            let lastIndex = IndexPath(item: count - 1, section: 0)
            collectionView.scrollToItem(at: lastIndex, at: .bottom, animated: false)
            collectionView.layoutIfNeeded()
            collectionView.setContentOffset(CGPoint(x: 0, y: bottomOffsetY(for: collectionView)), animated: false)
            CATransaction.commit()
        }

        private func pinToBottom(animated: Bool) {
            guard let collectionView else { return }
            let targetY = bottomOffsetY(for: collectionView)
            guard abs(collectionView.contentOffset.y - targetY) > 0.5 else { return }
            collectionView.setContentOffset(CGPoint(x: 0, y: targetY), animated: animated)
        }

        /// Distance from the visible bottom edge to the end of the content.
        ///
        /// Only `adjustedContentInset.bottom` participates: UIKit folds the
        /// composer safe-area inset, the home indicator and any explicit content
        /// inset into it, so the transcript never re-derives the composer height.
        private func distanceFromBottom(in scrollView: UIScrollView) -> CGFloat {
            let visibleBottom = scrollView.contentOffset.y + scrollView.bounds.height
            let contentBottom = scrollView.contentSize.height + scrollView.adjustedContentInset.bottom
            return max(0, contentBottom - visibleBottom)
        }

        private func bottomOffsetY(for scrollView: UIScrollView) -> CGFloat {
            let maxY = scrollView.contentSize.height
                - scrollView.bounds.height
                + scrollView.adjustedContentInset.bottom
            return max(-scrollView.adjustedContentInset.top, maxY)
        }

        func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
            isPinnedToBottom = true
            reportNearBottom(true)
            reportUnreadBelow(false)
            pinToBottom(animated: true)
            return false
        }

        func scrollViewWillEndDragging(
            _ scrollView: UIScrollView,
            withVelocity velocity: CGPoint,
            targetContentOffset: UnsafeMutablePointer<CGPoint>
        ) {
            let targetVisibleBottom = targetContentOffset.pointee.y + scrollView.bounds.height
            let targetDistance = scrollView.contentSize.height
                + scrollView.adjustedContentInset.bottom
                - targetVisibleBottom
            isPinnedToBottom = velocity.y >= 0 && targetDistance <= 40
        }

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            guard !isApplyingUpdate, didInitialScrollToBottom else { return }
            let distance = distanceFromBottom(in: scrollView)
            let nearBottom = distance <= 40
            if scrollView.isDragging || scrollView.isDecelerating || scrollView.isTracking {
                isPinnedToBottom = nearBottom
            }
            reportNearBottom(distance <= 100)
            if nearBottom {
                reportUnreadBelow(false)
            }
        }

        private func reportNearBottom(_ value: Bool) {
            guard isNearBottomBinding.wrappedValue != value else { return }
            DispatchQueue.main.async { [isNearBottomBinding] in
                if isNearBottomBinding.wrappedValue != value {
                    isNearBottomBinding.wrappedValue = value
                }
            }
        }

        private func reportUnreadBelow(_ value: Bool) {
            guard hasUnreadBelowBinding.wrappedValue != value else { return }
            DispatchQueue.main.async { [hasUnreadBelowBinding] in
                if hasUnreadBelowBinding.wrappedValue != value {
                    hasUnreadBelowBinding.wrappedValue = value
                }
            }
        }
    }
}
