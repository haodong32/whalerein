// Compact image thumbnails inside a user message bubble.
//
// A mixed user message keeps one gray bubble: the text renders normally and
// small square thumbnails follow it, so a photo never stretches the bubble or
// introduces a second inset. Tapping a thumbnail opens the full-screen viewer
// over every image in the message; the last visible cell carries the `+N`
// overlay when more images are attached than fit.

import SwiftUI
import UIKit
import WhaleReinMobile

struct InlineImageThumbnailStrip: View {
    let bridge: AppStateBridge
    let payloads: [BlockPayload]
    let hostId: String
    let sessionId: String

    @State private var presentation: ImageLightboxPresentation?
    @State private var failedReferences: Set<String> = []

    static let thumbnailSize: CGFloat = 64
    static let maximumVisible = 4
    private static let spacing: CGFloat = 6
    private static let cornerRadius: CGFloat = 10

    private var attachments: [InlineImageAttachment] {
        payloads.compactMap { InlineImageAttachment($0) }
    }

    private var visibleAttachments: [InlineImageAttachment] {
        Array(attachments.prefix(Self.maximumVisible))
    }

    private var overflow: Int {
        max(attachments.count - Self.maximumVisible, 0)
    }

    private var session: SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    var body: some View {
        HStack(spacing: Self.spacing) {
            ForEach(Array(visibleAttachments.enumerated()), id: \.offset) { index, attachment in
                cell(attachment: attachment, index: index)
            }
        }
        .fullScreenCover(item: $presentation) { presentation in
            ImageLightboxView(
                items: presentation.items,
                initialIndex: presentation.index
            )
        }
    }

    private func cell(attachment: InlineImageAttachment, index: Int) -> some View {
        let currentState = state(for: attachment)
        return Button {
            open(at: index, currentState: currentState)
        } label: {
            ZStack {
                Color(.tertiarySystemFill)
                thumbnailContent(attachment: attachment, state: currentState)
                if index == Self.maximumVisible - 1, overflow > 0 {
                    overflowBadge
                }
            }
            .frame(width: Self.thumbnailSize, height: Self.thumbnailSize)
            .clipShape(RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
            .contentShape(RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(verbatim: attachment.name.isEmpty ? L10n.conversationImage.string : attachment.name))
        .accessibilityIdentifier(
            "inlineImage.\(attachment.reference.isEmpty ? "image" : attachment.reference).\(suffix(for: currentState))"
        )
        .onAppear { ensure(attachment, manual: false) }
        .onDisappear { cancelAuto(attachment) }
    }

    @ViewBuilder
    private func thumbnailContent(
        attachment: InlineImageAttachment,
        state: InlineImageState
    ) -> some View {
        switch state {
        case .loaded(let url):
            ThumbnailImage(url: url, size: Self.thumbnailSize)
        case .downloading:
            ProgressView()
                .controlSize(.mini)
                .tint(.secondary)
        case .needsManualDownload, .failed:
            Image(systemName: state == .failed ? "arrow.clockwise" : "arrow.down.circle")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(.secondary)
        case .unavailable:
            Image(systemName: "photo")
                .font(.system(size: 16, weight: .regular))
                .foregroundStyle(.secondary)
        }
    }

    private var overflowBadge: some View {
        ZStack {
            Color.black.opacity(0.45)
            Text(verbatim: String(
                format: L10n.conversationImageGalleryMore.string,
                Int64(overflow)
            ))
            .font(.caption.weight(.semibold))
            .foregroundStyle(.white)
        }
        .clipShape(RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
    }

    private func suffix(for state: InlineImageState) -> String {
        switch state {
        case .loaded: "loaded"
        case .downloading: "loading"
        case .needsManualDownload: "download"
        case .failed: "retry"
        case .unavailable: "unavailable"
        }
    }

    private func transfer(for attachment: InlineImageAttachment) -> AttachmentTransfer? {
        bridge.attachmentTransfer(for: session, cacheKey: attachment.transferKey)
            ?? bridge.attachmentTransfer(for: session, ref: attachment.reference)
    }

    private func state(for attachment: InlineImageAttachment) -> InlineImageState {
        let resolved = InlineImageAttachmentModel.state(
            for: attachment,
            transfer: transfer(for: attachment)
        )
        guard failedReferences.contains(attachment.reference),
              transfer(for: attachment) == nil,
              attachment.available
        else { return resolved }
        return .failed
    }

    private func open(at index: Int, currentState: InlineImageState) {
        guard visibleAttachments.indices.contains(index) else { return }
        guard case .loaded = currentState else {
            // A tap while there is no verified copy asks Core for the bytes
            // instead of dropping the gesture.
            ensure(visibleAttachments[index], manual: true)
            return
        }
        Task { await present(at: index) }
    }

    /// Opens the viewer over every image of the message, not just the visible
    /// thumbnails: the `+N` overlay promises the hidden images are reachable, so
    /// the hidden ones are ensured (and awaited briefly) before paging starts.
    private func present(at index: Int) async {
        await ensureAllLoaded(timeout: 2.0)
        var items: [ImageLightboxItem] = []
        var requestedIndex = 0
        for (offset, attachment) in attachments.enumerated() {
            guard case .loaded(let url) = state(for: attachment) else { continue }
            if offset == index {
                requestedIndex = items.count
            }
            items.append(ImageLightboxItem(
                url: url,
                name: attachment.name,
                byteSize: attachment.size,
                pixelWidth: attachment.width > 0 ? Int(attachment.width) : nil,
                pixelHeight: attachment.height > 0 ? Int(attachment.height) : nil
            ))
        }
        guard !items.isEmpty else { return }
        presentation = ImageLightboxPresentation(items: items, index: requestedIndex)
    }

    /// Asks Core for any image that is not cached yet and waits until every
    /// available image is loaded or the deadline passes.
    private func ensureAllLoaded(timeout: TimeInterval) async {
        let pending = attachments.filter { attachment in
            guard case .loaded = state(for: attachment) else { return attachment.available }
            return false
        }
        guard !pending.isEmpty else { return }
        for attachment in pending {
            ensure(attachment, manual: true)
        }
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            bridge.refresh(.attachments)
            let stillPending = attachments.contains { attachment in
                guard attachment.available else { return false }
                if case .loaded = state(for: attachment) { return false }
                guard let transfer = transfer(for: attachment) else { return true }
                return transfer.state != .failed && transfer.state != .cancelled
            }
            if !stillPending { return }
            try? await Task.sleep(for: .milliseconds(50))
        }
    }

    private func ensure(_ attachment: InlineImageAttachment, manual: Bool) {
        failedReferences.remove(attachment.reference)
        let bridge = bridge
        let session = session
        Task {
            do {
                try await bridge.dispatch(.ensureAttachmentCached(
                    session: session,
                    cacheKey: attachment.cacheKey,
                    attachmentRef: attachment.reference,
                    mediaType: attachment.mediaType,
                    name: attachment.name,
                    size: attachment.size,
                    networkTier: NetworkTierMonitor.shared.tier,
                    manual: manual
                ))
            } catch {
                if transfer(for: attachment) == nil, attachment.available {
                    failedReferences.insert(attachment.reference)
                }
            }
        }
    }

    private func cancelAuto(_ attachment: InlineImageAttachment) {
        bridge.cancelQueuedAutoAttachment(session: session, cacheKey: attachment.transferKey)
    }
}

/// One decoded thumbnail. Decodes off the main thread through the shared
/// pipeline (memory cache first) so scrolling never blocks on a file read.
private struct ThumbnailImage: View {
    let url: URL
    let size: CGFloat

    @Environment(\.displayScale) private var displayScale
    @State private var decoded: UIImage?

    var body: some View {
        ZStack {
            if let image = decoded ?? ImagePipeline.shared.cachedImage(
                at: url,
                fitting: size,
                scale: displayScale
            ) {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
            }
        }
        .clipped()
        .task(id: url) {
            guard decoded == nil else { return }
            decoded = await ImagePipeline.shared.displayImage(
                at: url,
                fitting: size,
                scale: displayScale
            )
        }
    }
}
