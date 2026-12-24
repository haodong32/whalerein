// Custom compositional list layout that compensates `contentOffset` when
// self-sizing cells strictly above the visible viewport expand or shrink while
// the reader is browsing history, preventing sudden downward/upward drift.

import UIKit

final class TranscriptCollectionLayout: UICollectionViewCompositionalLayout {
    /// Returns true when above-viewport self-sizing should be offset-compensated
    /// (typically when the scroll anchor is in `.readingHistory` and no
    /// snapshot-level anchor preservation is already running).
    var shouldCompensateAboveViewportSelfSizing: () -> Bool = { false }

    static func makeListLayout() -> TranscriptCollectionLayout {
        var config = UICollectionLayoutListConfiguration(appearance: .plain)
        config.showsSeparators = false
        config.backgroundColor = .clear
        return TranscriptCollectionLayout { _, environment in
            NSCollectionLayoutSection.list(using: config, layoutEnvironment: environment)
        }
    }

    override func invalidationContext(
        forPreferredLayoutAttributes preferredAttributes: UICollectionViewLayoutAttributes,
        withOriginalAttributes originalAttributes: UICollectionViewLayoutAttributes
    ) -> UICollectionViewLayoutInvalidationContext {
        let context = super.invalidationContext(
            forPreferredLayoutAttributes: preferredAttributes,
            withOriginalAttributes: originalAttributes
        )
        guard shouldCompensateAboveViewportSelfSizing(),
              let collectionView
        else {
            return context
        }
        let deltaY = preferredAttributes.frame.height - originalAttributes.frame.height
        guard abs(deltaY) > 0.5 else { return context }
        let visibleTop = collectionView.contentOffset.y + collectionView.adjustedContentInset.top
        // Only compensate cells strictly above the visible top edge so cells
        // currently on screen expand naturally downward from their top edge.
        if originalAttributes.frame.maxY <= visibleTop + 0.5 {
            context.contentOffsetAdjustment.y += deltaY
        }
        return context
    }
}
