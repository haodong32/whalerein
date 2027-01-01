// Floating attachment menu overlay hoisted outside `ComposerView`'s
// `.safeAreaInset` and `inputRow`'s `.liquidGlass` container.
//
// Rendering the menu in `ConversationView`'s top-level overlay avoids nesting
// `.glassEffect` inside another `.glassEffect` (which breaks transitions and
// adds frame latency on iOS 26), prevents overlapping the composer options bar
// and draft tray inside the pill, and provides a full-screen tap-to-dismiss
// scrim without inflating `composerHeight`.

import SwiftUI

struct ComposerAttachMenuOverlay: View {
    let hostName: String
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    let isCameraAvailable: Bool
    let bottomInset: CGFloat
    @Binding var isExpanded: Bool
    let onSelectRemoteFiles: () -> Void
    let onSelectPhotos: () -> Void
    let onSelectCamera: () -> Void
    let onSelectLocalFiles: () -> Void
    let onPasteClipboardImage: (() -> Void)?

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var transitionAnimation: Animation {
        reduceMotion
            ? .easeInOut(duration: 0.16)
            : .spring(response: 0.28, dampingFraction: 0.86)
    }

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            if isExpanded {
                Color.black.opacity(0.001)
                    .ignoresSafeArea()
                    .contentShape(Rectangle())
                    .onTapGesture {
                        withAnimation(transitionAnimation) {
                            isExpanded = false
                        }
                    }
                    .accessibilityHidden(true)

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
                .padding(.leading, 16)
                .padding(.bottom, max(bottomInset, 54) + 6)
                .transition(
                    reduceMotion
                        ? .opacity
                        : .scale(scale: 0.90, anchor: UnitPoint(x: 0.12, y: 1.0))
                            .combined(with: .opacity)
                )
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottomLeading)
        .allowsHitTesting(isExpanded)
    }

    private func collapseAndRun(_ action: @escaping () -> Void) {
        withAnimation(transitionAnimation) {
            isExpanded = false
        }
        // Let the collapse transition start cleanly before presenting a modal
        // OS picker sheet so the two animations never fight on the same frame.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) {
            action()
        }
    }
}

/// Shared menu card rendered by both `ComposerAttachMenuOverlay` (production
/// conversation) and standalone `ComposerAttachAnchorView` (showcase/snapshots).
struct ComposerAttachMenuCard: View {
    let hostName: String
    let isHostOnline: Bool
    let hasClipboardImage: Bool
    let isCameraAvailable: Bool
    let onSelectRemoteFiles: () -> Void
    let onSelectPhotos: () -> Void
    let onSelectCamera: () -> Void
    let onSelectLocalFiles: () -> Void
    let onPasteClipboardImage: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            remoteHostRow
            Divider()
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
            if hasClipboardImage, let onPasteClipboardImage {
                localRow(
                    title: L10nKey.composerAttachPasteImage.string,
                    symbol: "doc.on.clipboard",
                    action: onPasteClipboardImage
                )
            }
            localRow(
                title: L10nKey.composerAttachPhotoLibrary.string,
                symbol: "photo.on.rectangle",
                action: onSelectPhotos
            )
            if isCameraAvailable {
                localRow(
                    title: L10nKey.composerAttachCamera.string,
                    symbol: "camera",
                    action: onSelectCamera
                )
            }
            localRow(
                title: L10nKey.composerAttachLocalFiles.string,
                symbol: "doc",
                action: onSelectLocalFiles
            )
        }
        .padding(6)
        .frame(minWidth: 216, maxWidth: 256, alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityAddTraits(.isModal)
        .accessibilityIdentifier("composer.attach.menu")
    }

    private var remoteHostRow: some View {
        Button(action: onSelectRemoteFiles) {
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
}

/// Attaches the floating `+` menu overlay to `ConversationView` outside the
/// bottom `.safeAreaInset`, probing the pasteboard lazily on expand instead of
/// synchronously in `body`.
struct ConversationAttachOverlayModifier: ViewModifier {
    let bridge: AppStateBridge
    let hostId: String
    let isHostOnline: Bool
    let composerHeight: CGFloat
    @Binding var attachExpanded: Bool
    @Binding var composerFocused: Bool
    @Binding var showsRemoteBrowser: Bool
    @Binding var remoteBrowserSeedsDraftCards: Bool
    let intake: ComposerAttachmentIntake

    @State private var hasClipboardImage = false

    private var hostName: String {
        bridge.host(hostId)?.displayName ?? ""
    }

    func body(content: Content) -> some View {
        content
            .overlay(alignment: .bottomLeading) {
                ComposerAttachMenuOverlay(
                    hostName: hostName,
                    isHostOnline: isHostOnline,
                    hasClipboardImage: hasClipboardImage,
                    isCameraAvailable: intake.isCameraAvailable,
                    bottomInset: composerHeight,
                    isExpanded: $attachExpanded,
                    onSelectRemoteFiles: {
                        bridge.openRemoteBrowserForSession(
                            mode: .multiSelectReference,
                            seedFromDraftCards: true
                        )
                        remoteBrowserSeedsDraftCards = true
                        showsRemoteBrowser = true
                    },
                    onSelectPhotos: {
                        if bridge.remainingLocalImageQuota > 0 {
                            intake.isShowingPhotos = true
                        } else {
                            intake.failure = .stagingFailed
                        }
                    },
                    onSelectCamera: {
                        Task { await intake.requestCamera() }
                    },
                    onSelectLocalFiles: { intake.isShowingFiles = true },
                    onPasteClipboardImage: {
                        guard let image = PlatformPasteboard.image else { return }
                        Task { await intake.stagePastedImage(image) }
                    }
                )
            }
            .onChange(of: attachExpanded) { _, expanded in
                guard expanded else { return }
                if composerFocused { composerFocused = false }
                if bridge.composerCompletionPresentation != nil {
                    bridge.dismissComposerCompletion()
                }
                hasClipboardImage = PlatformPasteboard.hasImages
            }
            .onChange(of: composerFocused) { _, isFocused in
                if isFocused, attachExpanded { attachExpanded = false }
            }
    }
}
