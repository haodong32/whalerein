// Independent Liquid Glass (+) anchor button that rotates smoothly into (x)
// while presenting a pure 4-item glass popover anchored 8pt directly above it.

import SwiftUI

struct ComposerAttachAnchorView: View {
    let hostName: String
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    /// Whether this device has a camera. The Simulator and Mac Catalyst do not,
    /// and a dead Camera row must never appear in the menu.
    let isCameraAvailable: Bool
    /// True when nested inside the full-width Liquid Glass composer container
    /// (34pt circle symmetric with the send button).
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
        onSelectRemoteFiles: @escaping () -> Void,
        onSelectPhotos: @escaping () -> Void,
        onSelectCamera: @escaping () -> Void,
        onSelectLocalFiles: @escaping () -> Void,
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
            : .spring(response: 0.32, dampingFraction: 0.84)
    }

    private var buttonSize: CGFloat { embedded ? 34 : 44 }

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            if isExpanded {
                menuCard
                    .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                    .offset(x: embedded ? -5 : 0, y: embedded ? -48 : -52)
                    .transition(
                        reduceMotion
                            ? .opacity
                            : .scale(scale: 0.86, anchor: UnitPoint(x: 0.12, y: 1.0))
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
        .animation(transitionAnimation, value: isExpanded)
    }

    private var menuCard: some View {
        VStack(alignment: .leading, spacing: 2) {
            remoteHostRow
            Divider()
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
            if hasClipboardImage, let onPasteClipboardImage {
                localRow(
                    title: L10nKey.composerAttachPasteImage.string,
                    symbol: "doc.on.clipboard"
                ) {
                    collapseAndRun(onPasteClipboardImage)
                }
            }
            localRow(
                title: L10nKey.composerAttachPhotoLibrary.string,
                symbol: "photo.on.rectangle"
            ) {
                collapseAndRun(onSelectPhotos)
            }
            if isCameraAvailable {
                localRow(title: L10nKey.composerAttachCamera.string, symbol: "camera") {
                    collapseAndRun(onSelectCamera)
                }
            }
            localRow(title: L10nKey.composerAttachLocalFiles.string, symbol: "doc") {
                collapseAndRun(onSelectLocalFiles)
            }
        }
        .padding(6)
        .frame(minWidth: 216, maxWidth: 256, alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityAddTraits(.isModal)
        .accessibilityIdentifier("composer.attach.menu")
    }

    private var remoteHostRow: some View {
        Button {
            collapseAndRun(onSelectRemoteFiles)
        } label: {
            HStack(spacing: 10) {
                Image(systemName: "laptopcomputer")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(isHostOnline ? Color.accentColor : Color.secondary)
                    .frame(width: 30, height: 30)
                    .background(Color(.secondarySystemFill), in: Circle())
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 5) {
                        Text(
                            isHostOnline
                                ? L10nKey.composerAttachHostFiles.string
                                : L10nKey.composerAttachHostOffline.string
                        )
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(isHostOnline ? .primary : .secondary)
                            .lineLimit(1)
                        Circle()
                            .fill(isHostOnline ? Color.green : Color.red)
                            .frame(width: 6, height: 6)
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: hostName)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: 4)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 7)
            .background(
                Color.accentColor.opacity(isHostOnline ? 0.12 : 0.05),
                in: RoundedRectangle(cornerRadius: 16, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
        .buttonStyle(.plain)
        .disabled(!isHostOnline)
        .opacity(isHostOnline ? 1 : 0.55)
        .accessibilityIdentifier("composer.attach.remote")
    }

    private func localRow(
        title: String,
        symbol: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 10) {
                Image(systemName: symbol)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(.primary)
                    .frame(width: 30, height: 30)
                    .background(Color(.tertiarySystemFill), in: Circle())
                    .accessibilityHidden(true)

                Text(title)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)

                Spacer(minLength: 4)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .contentShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        }
        .buttonStyle(.plain)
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
