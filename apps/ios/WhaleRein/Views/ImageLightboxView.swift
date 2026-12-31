// Native full-screen image viewer.
//
// Immersive black canvas over the message's verified local images: horizontal
// paging with a page indicator, pinch and double-tap zoom, drag-down dismiss,
// and a bottom bar for save-to-Photos, system share and low-key metadata. Every
// decision lives in `ImageLightboxModel`; the view only renders that state and
// forwards gestures. Present it from a `.fullScreenCover`.

import SwiftUI
import UIKit

struct ImageLightboxView: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(\.displayScale) private var displayScale
    @State private var model: ImageLightboxModel
    @State private var dragTranslation: CGSize = .zero
    @State private var pinchStartScale: Double?
    @State private var scrollPage: Int?
    private let usesZoomTransition: Bool
    private let onPageChange: ((Int) -> Void)?

    /// Debug-only fixed bitmaps so golden snapshots can capture the viewer
    /// chrome with a real image instead of the asynchronous decode spinner.
    #if DEBUG
    private var debugImages: [String: UIImage] = [:]
    #endif

    #if DEBUG
    /// Golden-snapshot constructor with fixed bitmaps for the pages.
    init(items: [ImageLightboxItem], initialIndex: Int = 0, debugImages: [String: UIImage]) {
        self.debugImages = debugImages
        self.usesZoomTransition = false
        self.onPageChange = nil
        let initialModel = ImageLightboxModel(
            items: items,
            initialIndex: initialIndex,
            save: { url in await ImageLightboxPhotoLibrary.save(url) }
        )
        _model = State(initialValue: initialModel)
        _scrollPage = State(initialValue: initialModel.index)
    }
    #endif

    init(
        items: [ImageLightboxItem],
        initialIndex: Int = 0,
        usesZoomTransition: Bool = false,
        onPageChange: ((Int) -> Void)? = nil
    ) {
        self.usesZoomTransition = usesZoomTransition
        self.onPageChange = onPageChange
        let initialModel = ImageLightboxModel(
            items: items,
            initialIndex: initialIndex,
            save: { url in await ImageLightboxPhotoLibrary.save(url) }
        )
        _model = State(initialValue: initialModel)
        _scrollPage = State(initialValue: initialModel.index)
    }

    var body: some View {
        GeometryReader { proxy in
            let pixelBudget = Self.pixelBudget(for: proxy.size, scale: displayScale)
            ZStack {
                Color.black
                    .opacity(backgroundOpacity)
                    .ignoresSafeArea()
                pager(size: proxy.size, pixelBudget: pixelBudget)
                    .ignoresSafeArea()
                    .offset(y: dragTranslation.height)
                    .scaleEffect(backgroundScale)
                chrome
                // Dedicated marker so the viewer root is queryable without a
                // container identifier overriding every child identifier.
                Color.clear
                    .frame(width: 1, height: 1)
                    .accessibilityElement()
                    .accessibilityIdentifier("imageLightbox")
                    .allowsHitTesting(false)
            }
        }
        .statusBarHidden()
        // Scope dark appearance to the lightbox subtree instead of
        // `.preferredColorScheme(.dark)`, which mutates the presenting window's
        // interface style mid-zoom and flashes the underlying conversation page
        // black and back to white in Light Mode.
        .environment(\.colorScheme, .dark)
        .presentationBackground(.black)
        .simultaneousGesture(dismissGesture, isEnabled: !usesZoomTransition)
        .onChange(of: model.index) { _, newIndex in
            onPageChange?(newIndex)
        }
    }

    // MARK: - Paging

    @ViewBuilder
    private func pager(size: CGSize, pixelBudget: Int) -> some View {
        // Render single-image viewers directly and multi-image viewers via
        // SwiftUI paging `ScrollView` instead of `TabView(.page)`. The latter
        // wraps `UIPageViewController`, whose lazy child mount leaves frame 0
        // blank black during the `.navigationTransition(.zoom)` capture.
        if model.items.count <= 1, let first = model.items.first {
            page(item: first, offset: 0, pixelBudget: pixelBudget)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            ScrollView(.horizontal) {
                HStack(spacing: 0) {
                    ForEach(Array(model.items.enumerated()), id: \.offset) { entry in
                        page(item: entry.element, offset: entry.offset, pixelBudget: pixelBudget)
                            .containerRelativeFrame([.horizontal, .vertical])
                            .id(entry.offset)
                    }
                }
                .scrollTargetLayout()
            }
            .scrollIndicators(.hidden)
            .scrollTargetBehavior(.paging)
            .scrollPosition(id: $scrollPage)
            .onChange(of: scrollPage) { _, newValue in
                if let newValue, newValue != model.index {
                    model.select(newValue)
                }
            }
            .onChange(of: model.index) { _, newValue in
                if scrollPage != newValue {
                    scrollPage = newValue
                }
            }
        }
    }

    private func page(item: ImageLightboxItem, offset: Int, pixelBudget: Int) -> some View {
        ImageLightboxPage(
            url: item.url,
            pixelBudget: pixelBudget,
            debugImage: debugImage(for: item),
            onPixelSize: { size in
                model.recordPixelSize(
                    width: Int(size.width.rounded()),
                    height: Int(size.height.rounded()),
                    at: offset
                )
            }
        )
        .scaleEffect(offset == model.index ? CGFloat(model.zoomScale) : 1)
        .contentShape(Rectangle())
        .simultaneousGesture(pinchGesture)
        .onTapGesture(count: 2) {
            withAnimation(.snappy(duration: 0.2)) { model.toggleZoom() }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(verbatim: model.imageAccessibilityLabel))
        .accessibilityValue(Text(verbatim: model.pageLabel))
        .accessibilityHint(Text(verbatim: model.dismissHint))
        .accessibilityIdentifier("imageLightbox.page")
    }

    private func debugImage(for item: ImageLightboxItem) -> UIImage? {
        #if DEBUG
        return debugImages[item.url.absoluteString]
        #else
        return nil
        #endif
    }

    private static func pixelBudget(for size: CGSize, scale: CGFloat) -> Int {
        let longestSide = max(size.width, size.height)
        return ImagePipeline.fullPixelBudget(for: Int((longestSide * scale).rounded(.up)))
    }

    // MARK: - Chrome

    private var chrome: some View {
        ImageLightboxChromeView(
            model: model,
            onClose: { dismiss() },
            onOpenSettings: openSettings
        )
    }

    // MARK: - Gestures and presentation

    private var pinchGesture: some Gesture {
        MagnifyGesture()
            .onChanged { value in
                let start = pinchStartScale ?? model.zoomScale
                pinchStartScale = start
                model.setZoom(start * Double(value.magnification))
            }
            .onEnded { _ in
                pinchStartScale = nil
                withAnimation(.snappy(duration: 0.2)) { model.setZoom(model.zoomScale) }
            }
    }

    private var dismissGesture: some Gesture {
        DragGesture(minimumDistance: 16)
            .onChanged { value in
                guard model.canDragDismiss,
                      abs(value.translation.height) > abs(value.translation.width)
                else { return }
                dragTranslation = value.translation
            }
            .onEnded { value in
                guard model.canDragDismiss else {
                    dragTranslation = .zero
                    return
                }
                switch model.dragDismissDecision(
                    translation: value.translation,
                    velocity: value.velocity
                ) {
                case .dismiss:
                    dismiss()
                case .cancel:
                    withAnimation(.snappy(duration: 0.25)) { dragTranslation = .zero }
                }
            }
    }

    private var dragProgress: Double {
        model.dragProgress(translation: dragTranslation)
    }

    private var backgroundOpacity: Double {
        1 - dragProgress * 0.55
    }

    private var backgroundScale: CGFloat {
        1 - CGFloat(dragProgress) * 0.12
    }

    private func openSettings() {
        guard let url = URL(string: UIApplication.openSettingsURLString) else { return }
        UIApplication.shared.open(url)
    }
}
