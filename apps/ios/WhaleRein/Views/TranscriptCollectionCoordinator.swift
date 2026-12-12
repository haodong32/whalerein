// Coordinator for TranscriptCollectionView: diffing, targeted cell
// reconfiguration, zero-jump older-history prepend, and smooth bottom pinning.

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
        private var isNearBottomBinding: Binding<Bool>

        private weak var collectionView: TranscriptUIKitCollectionView?
        private var dataSource: UICollectionViewDiffableDataSource<Int, TranscriptRowID>?

        private var itemsById: [String: TimelineItem] = [:]
        private var messageFingerprints: [String: TranscriptMessageFingerprint] = [:]
        private var lastHistoryFingerprint: TranscriptHistoryFingerprint?
        private var lastFirstMessageId: String?
        private var lastMessageIds: [String] = []
        private var lastConversationRevision: UInt64?
        private var lastReasoningVisible: Bool?
        private var lastExpandedBlockIds: Set<String> = []
        private var lastShowsWorking = false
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
            isNearBottom: Binding<Bool>
        ) {
            self.bridge = bridge
            self.hostId = hostId
            self.sessionId = sessionId
            self.isNearBottomBinding = isNearBottom
        }

        func configure(collectionView: TranscriptUIKitCollectionView) {
            self.collectionView = collectionView

            let cellRegistration = UICollectionView.CellRegistration<UICollectionViewCell, TranscriptRowID> {
                [weak self] cell, _, rowId in
                guard let self else { return }
                cell.backgroundConfiguration = .clear()
                switch rowId {
                case .historyHeader:
                    cell.contentConfiguration = UIHostingConfiguration {
                        ConversationHistoryHeaderView(bridge: self.bridge)
                    }
                    .margins(.all, EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
                case .message(let itemId):
                    if let item = self.itemsById[itemId] {
                        let bridge = self.bridge
                        let reasoningVisible = self.reasoningVisible
                        let hostId = self.hostId
                        let sessionId = self.sessionId
                        cell.contentConfiguration = UIHostingConfiguration {
                            MessageRowView(
                                bridge: bridge,
                                item: item,
                                reasoningVisible: reasoningVisible,
                                hostId: hostId,
                                sessionId: sessionId
                            )
                        }
                        .margins(.all, EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
                    }
                case .working:
                    let bridge = self.bridge
                    cell.contentConfiguration = UIHostingConfiguration {
                        WorkingPreviewView(bridge: bridge)
                    }
                    .margins(.all, EdgeInsets(top: 8, leading: 16, bottom: 8, trailing: 16))
                }
            }

            dataSource = UICollectionViewDiffableDataSource<Int, TranscriptRowID>(
                collectionView: collectionView
            ) { collectionView, indexPath, itemIdentifier in
                collectionView.dequeueConfiguredReusableCell(
                    using: cellRegistration,
                    for: indexPath,
                    item: itemIdentifier
                )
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
            let showsWorking = isLive && (!bridge.live.isEmpty || (bridge.isConversationRunning && !bridge.isSending))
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
               bridge.expandedBlockIds == lastExpandedBlockIds,
               showsWorking == lastShowsWorking {
                if forceScroll {
                    isPinnedToBottom = true
                    reportNearBottom(true)
                    pinToBottom(animated: true)
                } else if isPinnedToBottom && liveGrew {
                    scheduleBottomPin()
                }
                return
            }

            lastConversationRevision = conversation?.revision
            lastReasoningVisible = reasoningVisible
            lastExpandedBlockIds = bridge.expandedBlockIds
            lastShowsWorking = showsWorking

            let timeline = conversation?.timeline ?? []
            let history = conversation?.history
            let showsHeader = history != nil && !timeline.isEmpty
                && (history?.loading == true || history?.error != nil || history?.hasMore == true)

            var nextItemsById: [String: TimelineItem] = Dictionary(minimumCapacity: timeline.count)
            var nextMessageIds: [String] = []
            nextMessageIds.reserveCapacity(timeline.count)
            var changedRows: [TranscriptRowID] = []

            for item in timeline {
                nextItemsById[item.id] = item
                nextMessageIds.append(item.id)
                let fp = TranscriptMessageFingerprint(
                    item: item,
                    reasoningVisible: reasoningVisible,
                    expandedBlockIds: bridge.expandedBlockIds
                )
                if let previous = messageFingerprints[item.id], previous != fp {
                    changedRows.append(.message(item.id))
                }
                messageFingerprints[item.id] = fp
            }
            itemsById = nextItemsById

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
                scrollToBottomInitial()
            } else if forceScroll {
                isPinnedToBottom = true
                reportNearBottom(true)
                pinToBottom(animated: true)
            } else if isPinnedToBottom && !isPrepend && (didAppendOrToggleWorking || liveGrew) {
                scheduleBottomPin()
            }
        }

        private func resetSessionState() {
            didInitialScrollToBottom = false
            isPinnedToBottom = true
            lastFirstMessageId = nil
            lastMessageIds = []
            lastConversationRevision = nil
            lastReasoningVisible = nil
            lastExpandedBlockIds.removeAll()
            lastShowsWorking = false
            itemsById.removeAll()
            messageFingerprints.removeAll()
            lastHistoryFingerprint = nil
            lastLiveLength = 0
            reportNearBottom(true)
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

        private func bottomOffsetY(for scrollView: UIScrollView) -> CGFloat {
            max(
                -scrollView.adjustedContentInset.top,
                scrollView.contentSize.height - scrollView.bounds.height + scrollView.adjustedContentInset.bottom
            )
        }

        func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
            isPinnedToBottom = true
            reportNearBottom(true)
            pinToBottom(animated: true)
            return false
        }

        func scrollViewWillEndDragging(
            _ scrollView: UIScrollView,
            withVelocity velocity: CGPoint,
            targetContentOffset: UnsafeMutablePointer<CGPoint>
        ) {
            let targetY = targetContentOffset.pointee.y
            let maxY = bottomOffsetY(for: scrollView)
            if velocity.y < 0 || maxY - targetY > 40 {
                isPinnedToBottom = false
            } else {
                isPinnedToBottom = true
            }
        }

        func scrollViewDidScroll(_ scrollView: UIScrollView) {
            guard !isApplyingUpdate, didInitialScrollToBottom else { return }
            let maxY = bottomOffsetY(for: scrollView)
            let distanceFromBottom = maxY - scrollView.contentOffset.y
            let nearBottom = distanceFromBottom <= 40
            if scrollView.isDragging || scrollView.isDecelerating || scrollView.isTracking {
                isPinnedToBottom = nearBottom
            }
            reportNearBottom(distanceFromBottom <= 100)
        }

        private func reportNearBottom(_ value: Bool) {
            guard isNearBottomBinding.wrappedValue != value else { return }
            DispatchQueue.main.async { [isNearBottomBinding] in
                if isNearBottomBinding.wrappedValue != value {
                    isNearBottomBinding.wrappedValue = value
                }
            }
        }
    }
}
