// Pure renderer for one inline image state in a fixed frame.
//
// The frame never depends on the decoded image, so a late decode cannot resize
// the row. Snapshot tests drive this view with explicit states.

import SwiftUI
import UIKit
import WhaleReinMobile

/// Renders one inline image state in a fixed frame. The frame never depends on
/// the decoded image, so a late decode cannot resize the row.
struct InlineImageAttachmentContent: View {
    let state: InlineImageState
    let attachment: InlineImageAttachment
    let frame: CGSize
    var cornerRadius: CGFloat = InlineImageAttachmentModel.cornerRadius
    var onOpen: (() -> Void)? = nil
    var onCancel: (() -> Void)? = nil
    var onDownload: (() -> Void)? = nil
    var onRetry: (() -> Void)? = nil

    @Environment(\.displayScale) private var displayScale
    @State private var decoded: UIImage?
    @State private var decodedURL: URL?
    /// URL whose decode attempts both failed. Keying by URL (matching
    /// `decodedURL`) avoids flashing the unavailable surface on the first frame
    /// when a reused view switches to a new URL, and prevents a prior failure
    /// from leaking across URL changes.
    @State private var decodeFailedURL: URL?

    var body: some View {
        content
            .frame(width: frame.width, height: frame.height)
            .clipShape(shape)
            .overlay { if cornerRadius > 0 { shape.strokeBorder(Color(.separator).opacity(0.35), lineWidth: 0.5) } }
            .contentShape(shape)
            .onTapGesture { if case .image = presentation { onOpen?() } }
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(accessibilityProjection.isButton ? .isButton : [])
            .accessibilityLabel(Text(verbatim: accessibilityProjection.label))
            .accessibilityValue(Text(verbatim: accessibilityProjection.value))
            .modifier(
                InlineImageActivation(
                    isEnabled: accessibilityProjection.primaryAction != nil,
                    action: performAccessibilityAction
                )
            )
            .accessibilityIdentifier(accessibilityIdentifier)
    }

    /// The one effective state the frame renders and announces. A verified file
    /// whose decode already failed is the shared unavailable surface, not a
    /// loaded image with an open action.
    private var presentation: InlineImagePresentation {
        InlineImageAttachmentModel.presentation(for: state, decodeFailedURL: decodeFailedURL)
    }

    private var accessibilityProjection: InlineImageAccessibility {
        InlineImageAttachmentModel.accessibility(
            for: state,
            decodeFailedURL: decodeFailedURL,
            attachment: attachment
        )
    }

    private func performAccessibilityAction() {
        switch accessibilityProjection.primaryAction {
        case .open: onOpen?()
        case .cancel: onCancel?()
        case .download: onDownload?()
        case .retry: onRetry?()
        case nil: break
        }
    }

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
    }

    private var isCompact: Bool {
        min(frame.width, frame.height) < 96
    }

    @ViewBuilder
    private var content: some View {
        switch presentation {
        case .image(let url):
            loadedImage(url)
        case .downloading(let progress):
            ZStack {
                Color(.tertiarySystemFill)
                progressRing(progress)
            }
        case .manualDownload(let size):
            ZStack {
                Color(.tertiarySystemFill)
                capsule(
                    icon: "arrow.down.circle",
                    title: InlineImageAttachmentModel.downloadCapsuleTitle(
                        size: size,
                        sizedFormat: L10n.conversationImageDownload.string,
                        sizeLess: L10n.conversationAttachmentDownload.string
                    ),
                    action: { onDownload?() }
                )
            }
        case .retry:
            ZStack {
                Color(.tertiarySystemFill)
                capsule(icon: "arrow.clockwise", title: L10n.conversationImageRetry.string) {
                    onRetry?()
                }
            }
        case .decodeFailed:
            // Keep the historical layered fill of the decode-failure frame; it
            // is announced and treated as unavailable exactly like the next
            // case, without changing the existing undecodable golden.
            ZStack {
                Color(.tertiarySystemFill)
                unavailableBody
            }
        case .unavailable:
            unavailableBody
        }
    }

    /// The shared unavailable surface: a verified attachment whose bytes the
    /// client cannot show (gone from the source, or not a decodable image).
    private var unavailableBody: some View {
        ZStack {
            Color(.tertiarySystemFill)
            if isCompact {
                Image(systemName: "photo")
                    .font(.system(size: 16, weight: .regular))
                    .foregroundStyle(.secondary)
            } else {
                VStack(spacing: 4) {
                    Image(systemName: "photo")
                        .font(.system(size: 18, weight: .regular))
                    Text(verbatim: L10n.conversationImageUnavailable.string)
                        .font(.caption2)
                        .multilineTextAlignment(.center)
                        .lineLimit(2)
                }
                .foregroundStyle(.secondary)
                .padding(8)
            }
        }
        .opacity(0.55)
    }

    private func loadedImage(_ url: URL) -> some View {
        let currentImage = (decodedURL == url ? decoded : nil) ?? cachedImage(url)
        return ZStack {
            Color(.tertiarySystemFill)
            if let image = currentImage {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
                    .transition(.opacity)
            } else {
                ProgressView()
                    .controlSize(.small)
                    .tint(.secondary)
            }
        }
        .clipped()
        .animation(.easeOut(duration: 0.15), value: currentImage != nil)
        .task(id: url) { await decode(url) }
    }

    private func cachedImage(_ url: URL) -> UIImage? {
        ImagePipeline.shared.cachedImage(
            at: url,
            fitting: frame.width,
            scale: displayScale
        )
    }

    private func decode(_ url: URL) async {
        guard decoded == nil || decodedURL != url else { return }
        if decodeFailedURL == url {
            decodeFailedURL = nil
        }
        if let image = await ImagePipeline.shared.displayImage(
            at: url,
            fitting: frame.width,
            scale: displayScale
        ) {
            guard !Task.isCancelled else { return }
            withAnimation(.easeOut(duration: 0.15)) {
                decoded = image
                decodedURL = url
            }
            return
        }
        // A process-wide purge (identity switch, memory warning) can fence the
        // decode this frame started. Retry once so a cached-elsewhere frame
        // cannot leave the image stuck on its placeholder.
        guard !Task.isCancelled else { return }
        guard let retried = await ImagePipeline.shared.displayImage(
            at: url,
            fitting: frame.width,
            scale: displayScale
        ) else {
            // Both attempts failed on bytes that exist: the file is not a
            // decodable image. Show the unavailable surface instead of a
            // placeholder that can never resolve.
            withAnimation(.easeOut(duration: 0.15)) {
                decodeFailedURL = url
            }
            return
        }
        withAnimation(.easeOut(duration: 0.15)) {
            decoded = retried
            decodedURL = url
        }
    }

    private func progressRing(_ progress: Double) -> some View {
        Button(action: { onCancel?() }) {
            ZStack {
                Circle()
                    .stroke(Color.secondary.opacity(0.25), lineWidth: 2.5)
                if progress > 0 {
                    Circle()
                        .trim(from: 0, to: progress)
                        .stroke(Color.accentColor, style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
                        .rotationEffect(.degrees(-90))
                } else {
                    ProgressView()
                        .controlSize(.mini)
                }
                Image(systemName: "xmark")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            }
            .frame(width: 34, height: 34)
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(L10n.conversationAttachmentCancel.key))
        .accessibilityIdentifier("inlineImage.cancel")
    }

    private func capsule(icon: String, title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            if isCompact {
                Image(systemName: icon)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.primary)
                    .frame(width: 30, height: 30)
                    .background(.regularMaterial, in: Circle())
                    .contentShape(Circle())
            } else {
                HStack(spacing: 6) {
                    Image(systemName: icon)
                        .font(.system(size: 12, weight: .semibold))
                    Text(verbatim: title)
                        .font(.caption.weight(.medium))
                        .lineLimit(1)
                }
                .foregroundStyle(.primary)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.regularMaterial, in: Capsule())
                .contentShape(Capsule())
            }
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: title))
        .accessibilityIdentifier("inlineImage.action")
    }

    private var accessibilityIdentifier: String {
        let key = attachment.reference.isEmpty ? "image" : attachment.reference
        return "inlineImage.\(key).\(accessibilityProjection.identifierSuffix)"
    }
}

/// Attaches the default VoiceOver action only when the effective presentation
/// offers one. An unavailable image is announced as inert rather than as a
/// button whose activation silently does nothing.
private struct InlineImageActivation: ViewModifier {
    let isEnabled: Bool
    let action: () -> Void

    @ViewBuilder
    func body(content: Content) -> some View {
        if isEnabled {
            content.accessibilityAction { action() }
        } else {
            content
        }
    }
}
