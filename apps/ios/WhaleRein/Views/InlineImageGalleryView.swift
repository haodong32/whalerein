// Gallery of consecutive inline images inside a message row.
//
// Layout follows the design: two images render as one row, three as a main
// image plus a stacked pair, and four or more as a 2x2 grid with a "+N" badge
// on the last cell. Tapping a loaded cell opens the lightbox at that image;
// per-cell download/retry actions stay on the cell itself.

import SwiftUI
import WhaleReinMobile

struct InlineImageGalleryView: View {
    let bridge: AppStateBridge
    let payloads: [BlockPayload]
    let hostId: String
    let sessionId: String
    var cornerRadius: CGFloat = InlineImageAttachmentModel.cornerRadius

    @Namespace private var zoomNamespace
    @State private var presentation: ImageLightboxPresentation?
    @State private var activeSourceIndex: Int = 0
    /// References whose ensure Core rejected before a transfer existed.
    @State private var failedReferences: Set<String> = []

    private var attachments: [InlineImageAttachment] {
        payloads.compactMap { InlineImageAttachment($0) }
    }

    private var session: SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    private var visibleCount: Int {
        InlineImageGalleryLayout.visibleCount(attachments.count)
    }

    private var overflow: Int {
        InlineImageGalleryLayout.overflowCount(attachments.count)
    }

    var body: some View {
        let height = InlineImageGalleryLayout.height(count: attachments.count)
        GeometryReader { proxy in
            // Narrow windows (iPhone SE, iPad split view) must not clip a
            // fixed 300pt grid, so the frames are computed from the width the
            // row actually offers.
            let totalWidth = min(InlineImageGalleryLayout.width, max(proxy.size.width, 0))
            grid(frames: InlineImageGalleryLayout.cellFrames(
                count: attachments.count,
                totalWidth: totalWidth
            ))
            .frame(width: totalWidth, height: height)
        }
        .frame(height: height)
        .frame(maxWidth: InlineImageGalleryLayout.width)
        .onAppear { ensureAllAutomatic() }
            .onDisappear { cancelQueuedAutomatic() }
            .fullScreenCover(item: $presentation) { presentation in
                ImageLightboxView(
                    items: presentation.items,
                    initialIndex: presentation.index,
                    usesZoomTransition: true,
                    onPageChange: { newIndex in
                        if presentation.items.indices.contains(newIndex),
                           let source = presentation.items[newIndex].sourceIndex {
                            activeSourceIndex = source
                        }
                    }
                )
                .navigationTransition(.zoom(sourceID: activeSourceIndex, in: zoomNamespace))
            }
    }

    @ViewBuilder
    private func grid(frames: [CGSize]) -> some View {
        let spacing = InlineImageGalleryLayout.spacing
        switch attachments.count {
        case 2:
            HStack(spacing: spacing) {
                cell(0, frames: frames)
                cell(1, frames: frames)
            }
        case 3:
            HStack(spacing: spacing) {
                cell(0, frames: frames)
                VStack(spacing: spacing) {
                    cell(1, frames: frames)
                    cell(2, frames: frames)
                }
            }
        default:
            VStack(spacing: spacing) {
                HStack(spacing: spacing) {
                    cell(0, frames: frames)
                    cell(1, frames: frames)
                }
                HStack(spacing: spacing) {
                    cell(2, frames: frames)
                    cell(3, frames: frames)
                }
            }
        }
    }

    @ViewBuilder
    private func cell(_ index: Int, frames: [CGSize]) -> some View {
        if attachments.indices.contains(index), frames.indices.contains(index) {
            let attachment = attachments[index]
            InlineImageAttachmentContent(
                state: state(at: index),
                attachment: attachment,
                frame: frames[index],
                cornerRadius: cornerRadius,
                onOpen: { openLightbox(at: index) },
                onCancel: { cancelActiveDownload(attachment) },
                onDownload: { ensure(attachment, manual: true) },
                onRetry: { ensure(attachment, manual: true) }
            )
            .overlay {
                if index == InlineImageGalleryLayout.maximumVisible - 1, overflow > 0 {
                    overflowBadge
                        .allowsHitTesting(false)
                }
            }
            .matchedTransitionSource(id: index, in: zoomNamespace)
        }
    }

    private var overflowBadge: some View {
        ZStack {
            Color.black.opacity(0.45)
            Text(verbatim: String(
                format: L10n.conversationImageGalleryMore.string,
                Int64(overflow)
            ))
            .font(.title3.weight(.semibold))
            .foregroundStyle(.white)
        }
        .clipShape(RoundedRectangle(
            cornerRadius: InlineImageAttachmentModel.cornerRadius,
            style: .continuous
        ))
        .accessibilityHidden(false)
    }

    private func transfer(for attachment: InlineImageAttachment) -> AttachmentTransfer? {
        bridge.attachmentTransfer(for: session, cacheKey: attachment.transferKey)
            ?? bridge.attachmentTransfer(for: session, ref: attachment.reference)
    }

    private func state(at index: Int) -> InlineImageState {
        let attachment = attachments[index]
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

    private func ensureAllAutomatic() {
        for attachment in attachments {
            ensure(attachment, manual: false)
        }
    }

    private func cancelQueuedAutomatic() {
        for attachment in attachments {
            bridge.cancelQueuedAutoAttachment(session: session, cacheKey: attachment.transferKey)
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

    private func cancelActiveDownload(_ attachment: InlineImageAttachment) {
        bridge.dispatchIgnoringFailure(
            .cancelAttachment(session: session, attachmentRef: attachment.reference)
        )
    }

    private func openLightbox(at cellIndex: Int) {
        var items: [ImageLightboxItem] = []
        var requestedIndex = 0
        for (index, attachment) in attachments.enumerated() {
            guard case .loaded(let url) = state(at: index) else { continue }
            if index == cellIndex {
                requestedIndex = items.count
            }
            items.append(ImageLightboxItem(
                url: url,
                name: attachment.name,
                byteSize: attachment.size,
                pixelWidth: attachment.width > 0 ? Int(attachment.width) : nil,
                pixelHeight: attachment.height > 0 ? Int(attachment.height) : nil,
                sourceIndex: min(index, InlineImageGalleryLayout.maximumVisible - 1)
            ))
        }
        guard !items.isEmpty else { return }
        activeSourceIndex = min(cellIndex, InlineImageGalleryLayout.maximumVisible - 1)
        presentation = ImageLightboxPresentation(items: items, index: requestedIndex)
    }
}
