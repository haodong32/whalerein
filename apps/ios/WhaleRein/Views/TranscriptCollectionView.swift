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
    var onDismissKeyboard: (() -> Void)? = nil

    func makeCoordinator() -> Coordinator {
        Coordinator(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            isNearBottom: $isNearBottom,
            hasUnreadBelow: $hasUnreadBelow,
            onInitialLayoutReady: onInitialLayoutReady,
            onReuseInComposer: onReuseInComposer,
            onDismissKeyboard: onDismissKeyboard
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
        // ComposerView is a SwiftUI `.safeAreaInset(edge: .bottom)` rather than
        // a UIKit `inputAccessoryView`, so `.onDrag` dismisses the keyboard
        // cleanly as soon as the user drags instead of requiring a long drag
        // past the composer into the keyboard's top edge.
        collectionView.keyboardDismissMode = .onDrag
        collectionView.contentInset = UIEdgeInsets(
            top: 12,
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
        collectionView.onLayoutGeometryChanged = { [weak coordinator = context.coordinator] visibleBottomDelta, preChangeOffsetY in
            coordinator?.handleLayoutGeometryChanged(
                visibleBottomDelta: visibleBottomDelta,
                preChangeOffsetY: preChangeOffsetY
            )
        }
        collectionView.onViewportWidthChanged = { [weak coordinator = context.coordinator] in
            coordinator?.handleViewportWidthChanged()
        }
        let dismissTap = UITapGestureRecognizer(
            target: context.coordinator,
            action: #selector(Coordinator.handleTranscriptBackgroundTap)
        )
        dismissTap.cancelsTouchesInView = false
        dismissTap.delegate = context.coordinator
        context.coordinator.dismissTapGesture = dismissTap
        collectionView.addGestureRecognizer(dismissTap)
        context.coordinator.configure(collectionView: collectionView)
        return collectionView
    }

    func updateUIView(_ collectionView: TranscriptUIKitCollectionView, context: Context) {
        context.coordinator.update(
            bridge: bridge,
            reasoningVisible: reasoningVisible,
            wrapCodeLines: wrapCodeLines,
            hostId: hostId,
            sessionId: sessionId,
            scrollToBottomTrigger: scrollToBottomTrigger,
            bottomContentInset: bottomContentInset,
            onInitialLayoutReady: onInitialLayoutReady,
            onReuseInComposer: onReuseInComposer,
            onDismissKeyboard: onDismissKeyboard
        )
    }
}
