// Native UIKit UICollectionView transcript host backed by DiffableDataSource
// and UIHostingConfiguration for cell recycling, 60-120fps streaming, instant
// bottom anchoring, and zero-jump older-history prepends.

import SwiftUI
import UIKit
import WhaleReinMobile

enum TranscriptRowID: Hashable {
    case historyHeader
    case message(String)
    case working
}

struct TranscriptCollectionView: UIViewRepresentable {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String
    let scrollToBottomTrigger: Int
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool

    func makeCoordinator() -> Coordinator {
        Coordinator(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow
        )
    }

    func makeUIView(context: Context) -> TranscriptUIKitCollectionView {
        var config = UICollectionLayoutListConfiguration(appearance: .plain)
        config.showsSeparators = false
        config.backgroundColor = .clear
        let layout = UICollectionViewCompositionalLayout.list(using: config)
        let collectionView = TranscriptUIKitCollectionView(frame: .zero, collectionViewLayout: layout)
        collectionView.backgroundColor = .clear
        collectionView.alwaysBounceVertical = true
        collectionView.keyboardDismissMode = .interactive
        collectionView.contentInset = UIEdgeInsets(top: 4, left: 0, bottom: 8, right: 0)
        collectionView.delegate = context.coordinator
        collectionView.onBoundsSizeChanged = { [weak coordinator = context.coordinator] in
            coordinator?.handleBoundsChange()
        }
        collectionView.onContentHeightGrew = { [weak coordinator = context.coordinator] in
            coordinator?.handleContentHeightGrew()
        }
        context.coordinator.configure(collectionView: collectionView)
        return collectionView
    }

    func updateUIView(_ collectionView: TranscriptUIKitCollectionView, context: Context) {
        context.coordinator.update(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger
        )
    }
}

final class TranscriptUIKitCollectionView: UICollectionView {
    var onBoundsSizeChanged: (() -> Void)?
    var onContentHeightGrew: (() -> Void)?
    private var lastBoundsSize: CGSize = .zero
    private var lastContentHeight: CGFloat = 0

    override func layoutSubviews() {
        super.layoutSubviews()
        if bounds.size != lastBoundsSize {
            lastBoundsSize = bounds.size
            onBoundsSizeChanged?()
        }
        let currentHeight = contentSize.height
        if currentHeight != lastContentHeight {
            let grew = currentHeight > lastContentHeight && lastContentHeight > 0
            lastContentHeight = currentHeight
            if grew {
                onContentHeightGrew?()
            }
        }
    }
}

struct TranscriptMessageFingerprint: Equatable {
    let item: TimelineItem
    let reasoningVisible: Bool
    let expandedHash: Int

    init(item: TimelineItem, reasoningVisible: Bool, expandedBlockIds: Set<String>) {
        self.item = item
        self.reasoningVisible = reasoningVisible
        var hasher = Hasher()
        if expandedBlockIds.contains(item.itemId) {
            hasher.combine(item.itemId)
        }
        for block in item.blocks where expandedBlockIds.contains(block.blockId) {
            hasher.combine(block.blockId)
        }
        self.expandedHash = hasher.finalize()
    }
}

struct TranscriptHistoryFingerprint: Equatable {
    let loading: Bool
    let hasMore: Bool
    let canLoadOlder: Bool
    let errorCode: ErrorCode?

    init(history: HistoryView?) {
        self.loading = history?.loading ?? false
        self.hasMore = history?.hasMore ?? false
        self.canLoadOlder = history?.canLoadOlder ?? false
        self.errorCode = history?.error?.code
    }
}
