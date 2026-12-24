// Native UIKit UICollectionView transcript host backed by DiffableDataSource
// and UIHostingConfiguration for cell recycling, 60-120fps streaming, instant
// bottom anchoring, and zero-jump older-history prepends.

import SwiftUI
import UIKit
import WhaleReinMobile

struct TranscriptCollectionView: UIViewRepresentable {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    let hostId: String
    let sessionId: String
    let scrollToBottomTrigger: Int
    var bottomContentInset: CGFloat = 0
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool
    var onInitialLayoutReady: (() -> Void)? = nil

    func makeCoordinator() -> Coordinator {
        Coordinator(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady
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
        collectionView.contentInset = UIEdgeInsets(
            top: 4,
            left: 0,
            bottom: TranscriptUIKitCollectionView.baseBottomContentInset,
            right: 0
        )
        collectionView.applyBottomContentInset(bottomContentInset)
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            collectionView.topEdgeEffect.style = .soft
            collectionView.bottomEdgeEffect.style = .soft
        }
        #endif
        collectionView.delegate = context.coordinator
        collectionView.onLayoutGeometryChanged = { [weak coordinator = context.coordinator] in
            coordinator?.handleLayoutGeometryChanged()
        }
        context.coordinator.configure(collectionView: collectionView)
        return collectionView
    }

    func updateUIView(_ collectionView: TranscriptUIKitCollectionView, context: Context) {
        collectionView.applyBottomContentInset(bottomContentInset)
        context.coordinator.update(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            onInitialLayoutReady: onInitialLayoutReady
        )
    }
}

/// Collection view that funnels every geometry signal the scroll anchor needs
/// through one hook.
///
/// Three signals matter, and one signal alone is never enough:
/// - `bounds.size` changes when the viewport is first laid out or rotates;
/// - `contentSize.height` changes while self-sizing rows expand from their
///   estimated height, including the `0 -> non-zero` first transition;
/// - `adjustedContentInset` changes when the composer safe-area inset mounts,
///   grows (draft / approval / question bar) or the keyboard moves, which can
///   change `bounds.size` not at all.
final class TranscriptUIKitCollectionView: UICollectionView {
    static let baseBottomContentInset: CGFloat = 8

    var onLayoutGeometryChanged: (() -> Void)?
    private var geometrySampler = TranscriptGeometrySampler()
    private var baseExtraBottomInset: CGFloat = 0
    private var keyboardBottomOverlap: CGFloat = 0
    private var activeKeyboardEndFrame: CGRect?
    private var activeKeyboardScreenBounds: CGRect = .zero
    private var contentSizeObservation: NSKeyValueObservation?

    override init(frame: CGRect, collectionViewLayout layout: UICollectionViewLayout) {
        super.init(frame: frame, collectionViewLayout: layout)
        // Observe contentSize so async UIHostingConfiguration / StreamMarkdownView
        // self-sizing always schedules bottom convergence.
        contentSizeObservation = observe(\.contentSize, options: [.old, .new]) { [weak self] _, change in
            guard let self, change.oldValue != change.newValue else { return }
            self.sampleLayoutGeometry()
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    /// Computes exact geometric overlap between the keyboard frame and this
    /// collection view in window coordinates so we never double-count when
    /// SwiftUI has already shrunk the bounds above the keyboard.
    static func keyboardOverlap(
        collectionFrameInWindow: CGRect,
        keyboardEndFrame: CGRect,
        screenBounds: CGRect
    ) -> CGFloat {
        guard !collectionFrameInWindow.isNull,
              !collectionFrameInWindow.isEmpty,
              !keyboardEndFrame.isNull,
              !keyboardEndFrame.isEmpty,
              keyboardEndFrame.minY < screenBounds.maxY
        else { return 0 }
        let intersection = collectionFrameInWindow.intersection(keyboardEndFrame)
        guard !intersection.isNull else { return 0 }
        return max(0, intersection.height)
    }

    /// Keeps the transcript and its scroll indicator clear of the floating
    /// composer while the collection view extends edge-to-edge behind it.
    func applyBottomContentInset(_ extraBottomInset: CGFloat) {
        baseExtraBottomInset = max(0, extraBottomInset)
        recomputeBottomContentInset(notify: true)
    }

    /// Tracks the latest keyboard end frame and updates any overlap not already
    /// absorbed by SwiftUI shrinking `bounds`. Re-evaluated in `layoutSubviews`
    /// so SwiftUI's subsequent keyboard layout pass never double-counts height.
    func updateKeyboardFrame(_ endFrame: CGRect?, screenBounds: CGRect) {
        activeKeyboardEndFrame = endFrame
        activeKeyboardScreenBounds = screenBounds
        refreshKeyboardBottomOverlap(notify: false)
    }

    private func refreshKeyboardBottomOverlap(notify: Bool) {
        let overlap: CGFloat
        if let endFrame = activeKeyboardEndFrame {
            let frameInWindow = convert(bounds, to: nil)
            overlap = Self.keyboardOverlap(
                collectionFrameInWindow: frameInWindow,
                keyboardEndFrame: endFrame,
                screenBounds: activeKeyboardScreenBounds
            )
        } else {
            overlap = 0
        }
        guard abs(keyboardBottomOverlap - overlap) > 0.5 else { return }
        keyboardBottomOverlap = overlap
        recomputeBottomContentInset(notify: notify)
    }

    private func recomputeBottomContentInset(notify: Bool) {
        let target = Self.baseBottomContentInset + baseExtraBottomInset + keyboardBottomOverlap
        guard abs(contentInset.bottom - target) > 0.5
            || abs(verticalScrollIndicatorInsets.bottom - target) > 0.5
        else { return }
        contentInset.bottom = target
        verticalScrollIndicatorInsets.bottom = target
        if notify {
            sampleLayoutGeometry()
        }
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        guard window != nil else { return }
        sampleLayoutGeometry()
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        refreshKeyboardBottomOverlap(notify: false)
        sampleLayoutGeometry()
    }

    override func adjustedContentInsetDidChange() {
        super.adjustedContentInsetDidChange()
        sampleLayoutGeometry()
    }

    /// Samples the three geometry signals and forwards a single change hook.
    /// Exposed for tests; the layout, contentSize, and inset callbacks are the
    /// production entry points.
    func sampleLayoutGeometry() {
        let changed = geometrySampler.consume(
            viewportHeight: bounds.height,
            contentHeight: contentSize.height,
            adjustedTopInset: adjustedContentInset.top,
            adjustedBottomInset: adjustedContentInset.bottom
        )
        guard changed else { return }
        onLayoutGeometryChanged?()
    }
}

extension TranscriptUIKitCollectionView: TranscriptScrollHost {
    var viewportHeight: CGFloat { bounds.height }
    var contentHeight: CGFloat { contentSize.height }
    var adjustedTopInset: CGFloat { adjustedContentInset.top }
    var adjustedBottomInset: CGFloat { adjustedContentInset.bottom }
    var contentOffsetY: CGFloat { contentOffset.y }
    // `isDecelerating` is satisfied by the inherited `UIScrollView` property.
    var isUserInteracting: Bool { isDragging || isTracking || isDecelerating }

    func layoutNow() {
        layoutIfNeeded()
    }

    func scrollToRowBottom(_ index: Int, animated: Bool) {
        guard numberOfSections > 0,
              index >= 0,
              index < numberOfItems(inSection: 0)
        else { return }
        scrollToItem(at: IndexPath(item: index, section: 0), at: .bottom, animated: animated)
    }

    func setOffsetY(_ y: CGFloat, animated: Bool) {
        setContentOffset(CGPoint(x: 0, y: y), animated: animated)
    }

    func stopScrolling() {
        setContentOffset(contentOffset, animated: false)
        layer.removeAllAnimations()
    }
}
