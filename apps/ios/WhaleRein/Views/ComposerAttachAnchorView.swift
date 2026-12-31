// Independent Liquid Glass (+) anchor button that rotates smoothly into (x).
//
// When `embedded` is false (standalone showcase/snapshots), the view also hosts
// `ComposerAttachMenuCard` directly above the button. When `embedded` is true
// (inside the full-width Liquid Glass composer pill), `ConversationView` hosts
// `ComposerAttachMenuOverlay` outside the pill's `.liquidGlass` container so
// iOS 26 never nests `.glassEffect` layers and tapping anywhere outside
// dismisses the menu cleanly.

import SwiftUI

struct ComposerAttachAnchorView: View {
    let hostName: String
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    let isCameraAvailable: Bool
    let embedded: Bool
    @Binding var isExpanded: Bool
    let onSelectRemoteFiles: () -> Void
    let onSelectPhotos: () -> Void
    let onSelectCamera: () -> Void
    let onSelectLocalFiles: () -> Void
    let onPasteClipboardImage: (() -> Void)?

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    init(
        hostName: String,
        isHostOnline: Bool,
        hasClipboardImage: Bool = false,
        isCameraAvailable: Bool = true,
        embedded: Bool = false,
        isExpanded: Binding<Bool>,
        onSelectRemoteFiles: @escaping () -> Void = {},
        onSelectPhotos: @escaping () -> Void = {},
        onSelectCamera: @escaping () -> Void = {},
        onSelectLocalFiles: @escaping () -> Void = {},
        onPasteClipboardImage: (() -> Void)? = nil
    ) {
        self.hostName = hostName
        self.isHostOnline = isHostOnline
        self.hasClipboardImage = hasClipboardImage
        self.isCameraAvailable = isCameraAvailable
        self.embedded = embedded
        self._isExpanded = isExpanded
        self.onSelectRemoteFiles = onSelectRemoteFiles
        self.onSelectPhotos = onSelectPhotos
        self.onSelectCamera = onSelectCamera
        self.onSelectLocalFiles = onSelectLocalFiles
        self.onPasteClipboardImage = onPasteClipboardImage
    }

    private var transitionAnimation: Animation {
        reduceMotion
            ? .easeInOut(duration: 0.16)
            : .spring(response: 0.28, dampingFraction: 0.86)
    }

    private var buttonSize: CGFloat { embedded ? 34 : 44 }

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            if !embedded && isExpanded {
                ComposerAttachMenuCard(
                    hostName: hostName,
                    isHostOnline: isHostOnline,
                    hasClipboardImage: hasClipboardImage,
                    isCameraAvailable: isCameraAvailable,
                    onSelectRemoteFiles: { collapseAndRun(onSelectRemoteFiles) },
                    onSelectPhotos: { collapseAndRun(onSelectPhotos) },
                    onSelectCamera: { collapseAndRun(onSelectCamera) },
                    onSelectLocalFiles: { collapseAndRun(onSelectLocalFiles) },
                    onPasteClipboardImage: onPasteClipboardImage.map { action in
                        { collapseAndRun(action) }
                    }
                )
                .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                .offset(x: 0, y: -52)
                .transition(
                    reduceMotion
                        ? .opacity
                        : .scale(scale: 0.90, anchor: UnitPoint(x: 0.12, y: 1.0))
                            .combined(with: .opacity)
                )
            }

            Button {
                withAnimation(transitionAnimation) {
                    isExpanded.toggle()
                }
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: embedded ? 16 : 18, weight: .semibold))
                    .foregroundStyle(.primary)
                    .rotationEffect(.degrees(isExpanded ? 45 : 0))
                    .frame(width: buttonSize, height: buttonSize)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .modifier(AnchorCircleSurface(embedded: embedded))
            .accessibilityLabel(
                isExpanded
                    ? L10nKey.composerAttachClose.string
                    : L10nKey.composerAttachAdd.string
            )
            .accessibilityIdentifier("composer.attach.button")
        }
        .frame(width: buttonSize, height: buttonSize, alignment: .bottomLeading)
    }

    private func collapseAndRun(_ action: @escaping () -> Void) {
        withAnimation(transitionAnimation) {
            isExpanded = false
        }
        action()
    }
}

private struct AnchorCircleSurface: ViewModifier {
    let embedded: Bool

    @ViewBuilder
    func body(content: Content) -> some View {
        if embedded {
            content.background(Color(.tertiarySystemFill), in: Circle())
        } else {
            content.liquidGlass(in: Circle())
        }
    }
}
