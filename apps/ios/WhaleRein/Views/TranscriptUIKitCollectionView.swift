// Native UIKit UICollectionView subclass for the conversation transcript.
// Funnels viewport size, contentSize, and adjustedContentInset geometry
// signals through one hook and manages bottom content-inset ownership.

import UIKit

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

    var onLayoutGeometryChanged: ((CGFloat, CGFloat?) -> Void)?
    var onViewportWidthChanged: (() -> Void)?
    private var geometrySampler = TranscriptGeometrySampler()
    private var lastViewportWidth: CGFloat?
    private var baseExtraBottomInset: CGFloat = 0
    private var keyboardBottomOverlap: CGFloat = 0
    private var activeKeyboardEndFrameInWindow: CGRect?
    private var activeKeyboardReferenceBounds: CGRect = .zero
    private var contentSizeObservation: NSKeyValueObservation?
    private var isSuppressingLayoutGeometryNotifications = false
    private var isHandlingWidthChange = false
    private var pendingPreBoundsChangeOffsetY: CGFloat?

    override var bounds: CGRect {
        willSet {
            if abs(newValue.height - bounds.height) > 0.5,
               pendingPreBoundsChangeOffsetY == nil {
                pendingPreBoundsChangeOffsetY = contentOffset.y
            }
        }
    }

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

    /// Runs `body` while keeping `geometrySampler` synchronized with any inset
    /// mutations without firing re-entrant `onLayoutGeometryChanged` callbacks
    /// that would fight an explicit bottom-inset transaction.
    func performWithoutLayoutGeometryNotification<T>(_ body: () -> T) -> T {
        let wasSuppressing = isSuppressingLayoutGeometryNotifications
        isSuppressingLayoutGeometryNotifications = true
        defer { isSuppressingLayoutGeometryNotifications = wasSuppressing }
        return body()
    }

    /// Records the latest keyboard frame without mutating `contentInset.bottom`
    /// so `layoutSubviews()` can still apply overlap once non-empty bounds arrive.
    func rememberKeyboardFrame(_ endFrameInWindow: CGRect?, referenceBounds: CGRect) {
        activeKeyboardEndFrameInWindow = endFrameInWindow
        activeKeyboardReferenceBounds = referenceBounds
    }

    /// Computes the net `contentInset.bottom` change that applying
    /// `endFrameInWindow` would produce, without mutating `contentInset.bottom`
    /// yet. Lets the coordinator snapshot pre-clamp `contentOffset.y` and run
    /// the inset + offset change inside a single animation block.
    func pendingKeyboardBottomInsetDelta(
        _ endFrameInWindow: CGRect?,
        referenceBounds: CGRect
    ) -> CGFloat {
        let extraInset: CGFloat
        if let endFrame = endFrameInWindow {
            let frameInWindow = convert(bounds, to: nil)
            extraInset = Self.extraKeyboardInset(
                collectionFrameInWindow: frameInWindow,
                keyboardEndFrame: endFrame,
                referenceBounds: referenceBounds,
                bottomSafeAreaInset: safeAreaInsets.bottom
            )
        } else {
            extraInset = 0
        }
        guard abs(keyboardBottomOverlap - extraInset) > 0.5 else { return 0 }
        let target = Self.baseBottomContentInset + baseExtraBottomInset + extraInset
        let delta = target - contentInset.bottom
        return abs(delta) > 0.5 ? delta : 0
    }

    /// Keeps the transcript and its scroll indicator clear of the floating
    /// composer while the collection view extends edge-to-edge behind it.
    /// Returns the net change in `contentInset.bottom`.
    @discardableResult
    func applyBottomContentInset(_ extraBottomInset: CGFloat, notify: Bool = true) -> CGFloat {
        baseExtraBottomInset = max(0, extraBottomInset)
        return recomputeBottomContentInset(notify: notify)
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
            isHandlingWidthChange = true
            onViewportWidthChanged?()
        }
        super.layoutSubviews()
        _ = refreshKeyboardBottomOverlap(notify: false)
        sampleLayoutGeometry()
        isHandlingWidthChange = false
    }

    override func adjustedContentInsetDidChange() {
        super.adjustedContentInsetDidChange()
        sampleLayoutGeometry()
    }

    /// Samples the three geometry signals and forwards a single change hook.
    /// Exposed for tests; the layout, contentSize, and inset callbacks are the
    /// production entry points.
    func sampleLayoutGeometry() {
        if isSuppressingLayoutGeometryNotifications {
            geometrySampler.syncAdjustedBottomInset(adjustedContentInset.bottom)
            return
        }
        guard let change = geometrySampler.consumeChange(
            viewportHeight: bounds.height,
            contentHeight: contentSize.height,
            adjustedTopInset: adjustedContentInset.top,
            adjustedBottomInset: adjustedContentInset.bottom
        ) else {
            pendingPreBoundsChangeOffsetY = nil
            return
        }
        let preChangeOffsetY = pendingPreBoundsChangeOffsetY
        pendingPreBoundsChangeOffsetY = nil
        let visibleBottomDelta = isHandlingWidthChange ? 0 : change.visibleBottomDelta
        onLayoutGeometryChanged?(visibleBottomDelta, preChangeOffsetY)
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
