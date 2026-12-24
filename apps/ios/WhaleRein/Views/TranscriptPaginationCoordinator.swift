// Older-history prefetch and offset-preserving snapshot application for
// TranscriptCollectionView. The owner keeps the rows and the anchor; this
// type applies structural snapshots without moving the reader's viewport.

import SwiftUI
import UIKit
import WhaleReinMobile

/// The pagination seam of `TranscriptCollectionView.Coordinator`.
///
/// The owner keeps the projected rows and the anchor state machine; this type
/// owns older-history prefetch and the offset-preserving snapshot application
/// shared by prepends, head trims and reader-anchor preservation.
@MainActor
final class TranscriptPaginationCoordinator {
    private unowned let owner: TranscriptCollectionView.Coordinator

    init(owner: TranscriptCollectionView.Coordinator) {
        self.owner = owner
    }

    // Older-history prefetch ownership. The token fence keeps a completion
    // from a previous session or request from releasing the new owner's flag.
    private var isPrefetchingOlderHistory = false
    private var prefetchFence = TranscriptCompletionFence()

    /// Drops this session's prefetch state and invalidates its in-flight token.
    func resetForSession() {
        prefetchFence.invalidate()
        isPrefetchingOlderHistory = false
    }

    /// Automatically loads the previous history page when the reader
    /// scrolls near the top (or pulls down at the top of a short list),
    /// eliminating the need to tap "Load earlier" manually.
    func maybePrefetchOlderHistory() {
        guard !isPrefetchingOlderHistory,
              let scrollHost = owner.scrollHost,
              let history = owner.bridge.conversation?.history,
              history.canLoadOlder,
              !history.loading,
              history.error == nil,
              !(owner.bridge.conversation?.timeline.isEmpty ?? true)
        else { return }
        let distanceFromTop = scrollHost.contentOffsetY + scrollHost.adjustedTopInset
        let readerAtTop = owner.anchor.state == .readingHistory
            || (scrollHost.isUserInteracting && distanceFromTop <= 0)
        guard readerAtTop, distanceFromTop <= 240 else { return }
        isPrefetchingOlderHistory = true
        // The flag belongs to this request only: a completion that runs
        // after a session switch must not clear the flag for the new
        // session, and must not clear a flag a newer request re-took.
        let token = prefetchFence.begin()
        let bridge = self.owner.bridge
        Task { @MainActor [weak self] in
            await bridge.loadOlderHistory()
            guard let self, self.prefetchFence.isCurrent(token) else { return }
            self.isPrefetchingOlderHistory = false
        }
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
        guard let scrollHost = owner.scrollHost else { return }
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
            oldOffsetY: oldOffsetY,
            visibleTopInset: scrollHost.adjustedTopInset
        ) { rowId in
            dataSource.indexPath(for: rowId).flatMap { indexPath in
                self.owner.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
            }
        }
        if scrollHost.isDecelerating {
            scrollHost.stopScrolling()
        }
        owner.isApplyingOffsetPreserving = true
        UIView.performWithoutAnimation {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            dataSource.apply(snapshot, animatingDifferences: false)
            scrollHost.layoutNow()
            if let anchorRowId = anchor?.rowId,
               let anchorInViewport = anchor?.inViewport,
               let collectionView = owner.collectionView,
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
        owner.isApplyingOffsetPreserving = false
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
        guard let scrollHost = owner.scrollHost else { return }
        let oldOffsetY = scrollHost.contentOffsetY
        let oldRowIds = dataSource.snapshot().itemIdentifiers
        let oldIds = Set(oldRowIds)
        let newRowIds = snapshot.itemIdentifiers
        let oldFrame: (TranscriptRowID) -> CGRect? = { rowId in
            dataSource.indexPath(for: rowId).flatMap { indexPath in
                self.owner.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
            }
        }
        let anchor = TranscriptHeadTrimAnchor.select(
            oldRowIds: oldRowIds,
            newRowIds: newRowIds,
            oldOffsetY: oldOffsetY,
            visibleTopInset: scrollHost.adjustedTopInset,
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
        guard let scrollHost = owner.scrollHost else { return }
        let oldHeight = scrollHost.contentHeight
        let oldOffsetY = scrollHost.contentOffsetY
        let headOnly = headOnlySnapshot(snapshot, removing: appendedTailIds)
        owner.isApplyingOffsetPreserving = true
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
        owner.isApplyingOffsetPreserving = false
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
        guard let scrollHost = owner.scrollHost else { return }
        let oldOffsetY = scrollHost.contentOffsetY
        let newIds = Set(snapshot.itemIdentifiers)
        let oldIds = dataSource.snapshot().itemIdentifiers
        let anchor = TranscriptVisibleRowAnchor.select(
            oldRowIds: oldIds,
            survivingRowIds: newIds,
            oldOffsetY: oldOffsetY,
            visibleTopInset: scrollHost.adjustedTopInset
        ) { rowId in
            dataSource.indexPath(for: rowId).flatMap { indexPath in
                self.owner.collectionView?.layoutAttributesForItem(at: indexPath)?.frame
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
        guard let scrollHost = owner.scrollHost else { return }
        let oldHeight = scrollHost.contentHeight
        let oldOffsetY = scrollHost.contentOffsetY
        owner.isApplyingOffsetPreserving = true
        UIView.performWithoutAnimation {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            dataSource.apply(snapshot, animatingDifferences: false)
            scrollHost.layoutNow()
            let newAnchorMinY: CGFloat? = anchorRowId.flatMap { rowId in
                dataSource.indexPath(for: rowId).flatMap { indexPath in
                    owner.collectionView?.layoutAttributesForItem(at: indexPath)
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
        owner.isApplyingOffsetPreserving = false
    }

    /// Clamps a desired offset into the host's scrollable range.
    func clampedOffsetY(_ desired: CGFloat, for scrollHost: any TranscriptScrollHost) -> CGFloat {
        let minOffset = -scrollHost.adjustedTopInset
        let maxOffset = scrollHost.bottomOffsetY
        return min(maxOffset, max(minOffset, desired))
    }
}
