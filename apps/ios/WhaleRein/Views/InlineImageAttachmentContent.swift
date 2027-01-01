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
            .onTapGesture { if case .loaded = state { onOpen?() } }
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(accessibilityPrimaryAction != nil ? .isButton : [])
            .accessibilityLabel(Text(verbatim: accessibilityLabel))
            .accessibilityValue(Text(verbatim: accessibilityValue))
            .accessibilityAction { accessibilityPrimaryAction?() }
            .accessibilityIdentifier(accessibilityIdentifier)
    }

    private var accessibilityPrimaryAction: (() -> Void)? {
        switch state {
        case .loaded: onOpen
        case .downloading: onCancel
        case .needsManualDownload: onDownload
        case .failed: onRetry
        case .unavailable: nil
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
        switch state {
        case .loaded(let url):
            loadedImage(url)
        case .downloading(let progress):
            ZStack {
                Color(.tertiarySystemFill)
                progressRing(progress)
            }
        case .needsManualDownload(let size):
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
        case .failed:
            ZStack {
                Color(.tertiarySystemFill)
                capsule(icon: "arrow.clockwise", title: L10n.conversationImageRetry.string) {
                    onRetry?()
                }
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
            } else if decodeFailedURL == url {
                unavailableBody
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

    private var accessibilityLabel: String {
        switch state {
        case .loaded:
            return attachment.name.isEmpty
                ? L10n.conversationImage.string
                : attachment.name
        case .downloading:
            return L10n.conversationImageLoading.string
        case .needsManualDownload(let size):
            return String(
                format: L10n.conversationImageDownload.string,
                InlineImageAttachmentModel.byteCount(size)
            )
        case .failed:
            return L10n.conversationImageRetry.string
        case .unavailable:
            return L10n.conversationImageUnavailable.string
        }
    }

    private var accessibilityValue: String {
        guard case .downloading(let progress) = state, progress > 0 else { return "" }
        return "\(Int((progress * 100).rounded()))%"
    }

    private var accessibilityIdentifier: String {
        let suffix: String
        switch state {
        case .loaded: suffix = "loaded"
        case .downloading: suffix = "loading"
        case .needsManualDownload: suffix = "download"
        case .failed: suffix = "retry"
        case .unavailable: suffix = "unavailable"
        }
        let key = attachment.reference.isEmpty ? "image" : attachment.reference
        return "inlineImage.\(key).\(suffix)"
    }
}
