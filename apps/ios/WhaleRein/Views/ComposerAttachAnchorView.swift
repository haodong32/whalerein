// Native system Menu (+) attachment anchor button.
//
// Uses SwiftUI's native `Menu` so the control supports iOS press-drag-release
// selection, system item highlight and haptics, automatic keyboard avoidance,
// and iOS 26 Liquid Glass presentation without custom overlay choreography.

import SwiftUI

struct ComposerAttachAnchorView: View {
    let hostName: String
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    let isCameraAvailable: Bool
    let embedded: Bool
    let onSelectRemoteFiles: () -> Void
    let onSelectPhotos: () -> Void
    let onSelectCamera: () -> Void
    let onSelectLocalFiles: () -> Void
    let onPasteClipboardImage: (() -> Void)?

    init(
        hostName: String,
        isHostOnline: Bool,
        hasClipboardImage: Bool = false,
        isCameraAvailable: Bool = true,
        embedded: Bool = false,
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
        self.onSelectRemoteFiles = onSelectRemoteFiles
        self.onSelectPhotos = onSelectPhotos
        self.onSelectCamera = onSelectCamera
        self.onSelectLocalFiles = onSelectLocalFiles
        self.onPasteClipboardImage = onPasteClipboardImage
    }

    private var buttonSize: CGFloat { embedded ? 34 : 44 }

    var body: some View {
        Menu {
            Section {
                Button(action: onSelectRemoteFiles) {
                    Text(
                        isHostOnline
                            ? L10nKey.composerAttachHostFiles.string
                            : L10nKey.composerAttachHostOffline.string
                    )
                    if !hostName.isEmpty {
                        Text(verbatim: hostName)
                    }
                    Image(systemName: "laptopcomputer")
                }
                .disabled(!isHostOnline)
                .accessibilityIdentifier("composer.attach.remote")
            }

            Section {
                if hasClipboardImage, let onPasteClipboardImage {
                    Button(action: onPasteClipboardImage) {
                        Label(
                            L10nKey.composerAttachPasteImage.key,
                            systemImage: "doc.on.clipboard"
                        )
                    }
                }
                Button(action: onSelectPhotos) {
                    Label(
                        L10nKey.composerAttachPhotoLibrary.key,
                        systemImage: "photo.on.rectangle"
                    )
                }
                if isCameraAvailable {
                    Button(action: onSelectCamera) {
                        Label(
                            L10nKey.composerAttachCamera.key,
                            systemImage: "camera"
                        )
                    }
                }
                Button(action: onSelectLocalFiles) {
                    Label(
                        L10nKey.composerAttachLocalFiles.key,
                        systemImage: "doc"
                    )
                }
            }
        } label: {
            Image(systemName: "plus")
                .font(.system(size: embedded ? 16 : 18, weight: .semibold))
                .foregroundStyle(.primary)
                .frame(width: buttonSize, height: buttonSize)
                .modifier(AnchorCircleSurface(embedded: embedded))
                .contentShape(Circle())
        }
        .tint(.primary)
        .accessibilityLabel(L10nKey.composerAttachAdd.key)
        .accessibilityIdentifier("composer.attach.button")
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
