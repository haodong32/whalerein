// Native UIKit UICollectionView transcript host backed by DiffableDataSource
// and UIHostingConfiguration for cell recycling, 60-120fps streaming, instant
// bottom anchoring, and zero-jump older-history prepends.

import SwiftUI
import UIKit
import WhaleReinMobile

struct TranscriptCollectionView: UIViewRepresentable {
    let bridge: AppStateBridge
    let reasoningVisible: Bool
    var wrapCodeLines: Bool = false
    let hostId: String
    let sessionId: String
    let scrollToBottomTrigger: Int
    var bottomContentInset: CGFloat = 0
    @Binding var isNearBottom: Bool
    @Binding var hasUnreadBelow: Bool
    var onInitialLayoutReady: (() -> Void)? = nil
    var onReuseInComposer: ((String) -> Void)? = nil

    func makeCoordinator() -> Coordinator {
        Coordinator(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady,
            onReuseInComposer: onReuseInComposer
        )
    }

    func makeUIView(context: Context) -> TranscriptUIKitCollectionView {
        let layout = TranscriptCollectionLayout.makeListLayout()
        layout.shouldCompensateAboveViewportSelfSizing = { [weak coordinator = context.coordinator] in
            coordinator?.shouldCompensateAboveViewportSelfSizing ?? false
        }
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
        _ = collectionView.applyBottomContentInset(bottomContentInset)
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
        collectionView.onViewportWidthChanged = { [weak coordinator = context.coordinator] in
            coordinator?.handleViewportWidthChanged()
        }
        context.coordinator.configure(collectionView: collectionView)
        return collectionView
    }

    func updateUIView(_ collectionView: TranscriptUIKitCollectionView, context: Context) {
        let bottomInsetDelta = collectionView.applyBottomContentInset(bottomContentInset)
        if abs(bottomInsetDelta) > 0.5 {
            context.coordinator.handleComposerBottomInsetDelta(bottomInsetDelta)
        }
        context.coordinator.update(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            wrapCodeLines: wrapCodeLines,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            onInitialLayoutReady: onInitialLayoutReady,
            onReuseInComposer: onReuseInComposer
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
    var onViewportWidthChanged: (() -> Void)?
    private var geometrySampler = TranscriptGeometrySampler()
    private var lastViewportWidth: CGFloat?
    private var baseExtraBottomInset: CGFloat = 0
    private var keyboardBottomOverlap: CGFloat = 0
    private var activeKeyboardEndFrameInWindow: CGRect?
    private var activeKeyboardReferenceBounds: CGRect = .zero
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
    /// the view does not extend behind the keyboard.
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

    /// Extra keyboard bottom inset above `safeAreaInsets.bottom`. Because
    /// `UIScrollView.adjustedContentInset.bottom` already includes
    /// `safeAreaInsets.bottom` (e.g. the 34pt home indicator), subtracting it
    /// prevents double-counting when the keyboard covers the home indicator.
    static func extraKeyboardInset(
        collectionFrameInWindow: CGRect,
        keyboardEndFrame: CGRect,
        referenceBounds: CGRect,
        bottomSafeAreaInset: CGFloat
    ) -> CGFloat {
        let overlap = keyboardOverlap(
            collectionFrameInWindow: collectionFrameInWindow,
            keyboardEndFrame: keyboardEndFrame,
            screenBounds: referenceBounds
        )
        return max(0, overlap - max(0, bottomSafeAreaInset))
    }

    /// Keeps the transcript and its scroll indicator clear of the floating
    /// composer while the collection view extends edge-to-edge behind it.
    /// Returns the net change in `contentInset.bottom`.
    @discardableResult
    func applyBottomContentInset(_ extraBottomInset: CGFloat) -> CGFloat {
        baseExtraBottomInset = max(0, extraBottomInset)
        return recomputeBottomContentInset(notify: true)
    }

    /// Tracks the latest keyboard end frame (in window coordinates) and updates
    /// the extra bottom inset above `safeAreaInsets.bottom`. Returns the net
    /// change in `contentInset.bottom` so the coordinator can shift
    /// `contentOffset.y` in lockstep with the keyboard animation.
    @discardableResult
    func updateKeyboardFrame(_ endFrameInWindow: CGRect?, referenceBounds: CGRect) -> CGFloat {
        activeKeyboardEndFrameInWindow = endFrameInWindow
        activeKeyboardReferenceBounds = referenceBounds
        return refreshKeyboardBottomOverlap(notify: false)
    }

    @discardableResult
    private func refreshKeyboardBottomOverlap(notify: Bool) -> CGFloat {
        let extraInset: CGFloat
        if let endFrame = activeKeyboardEndFrameInWindow {
            let frameInWindow = convert(bounds, to: nil)
            extraInset = Self.extraKeyboardInset(
                collectionFrameInWindow: frameInWindow,
                keyboardEndFrame: endFrame,
                referenceBounds: activeKeyboardReferenceBounds,
                bottomSafeAreaInset: safeAreaInsets.bottom
            )
        } else {
            extraInset = 0
        }
        guard abs(keyboardBottomOverlap - extraInset) > 0.5 else { return 0 }
        keyboardBottomOverlap = extraInset
        return recomputeBottomContentInset(notify: notify)
    }

    @discardableResult
    private func recomputeBottomContentInset(notify: Bool) -> CGFloat {
        let target = Self.baseBottomContentInset + baseExtraBottomInset + keyboardBottomOverlap
        let delta = target - contentInset.bottom
        guard abs(delta) > 0.5
            || abs(verticalScrollIndicatorInsets.bottom - target) > 0.5
        else { return 0 }
        contentInset.bottom = target
        verticalScrollIndicatorInsets.bottom = target
        if notify {
            sampleLayoutGeometry()
        }
        return delta
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        guard window != nil else { return }
        sampleLayoutGeometry()
    }

    override func layoutSubviews() {
        let widthChanged: Bool
        if let previousWidth = lastViewportWidth, bounds.width > 0 {
            widthChanged = abs(bounds.width - previousWidth) > 0.5
        } else {
            widthChanged = false
        }
        if bounds.width > 0 {
            lastViewportWidth = bounds.width
        }
        if widthChanged {
            onViewportWidthChanged?()
        }
        super.layoutSubviews()
        _ = refreshKeyboardBottomOverlap(notify: false)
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
