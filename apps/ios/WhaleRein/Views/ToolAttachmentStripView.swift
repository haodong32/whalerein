// Compact strip of tool-result attachments inside an expanded tool detail.
//
// Images render as small thumbnails that open the lightbox; other media render
// as file chips that open Quick Look once a verified copy exists. Nothing is
// stored in @State: each cell resolves its transfer from the bridge on every
// render, addressed by the stable content key.

import QuickLook
import SwiftUI
import WhaleReinMobile

struct ToolAttachmentStripView: View {
    let attachments: [ToolAttachment]
    let bridge: AppStateBridge?
    let hostId: String
    let sessionId: String

    @Namespace private var zoomNamespace
    @State private var presentation: ImageLightboxPresentation?
    @State private var activeSourceIndex: Int = 0
    @State private var previewURL: URL?
    /// Stable keys whose ensure Core rejected before a transfer existed.
    @State private var failedKeys: Set<String> = []

    private var entries: [InlineImageAttachment] {
        attachments.map { InlineImageAttachment($0) }
    }

    private var session: SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(Array(entries.enumerated()), id: \.offset) { index, attachment in
                    cell(index: index, attachment: attachment)
                }
            }
            .padding(.vertical, 2)
        }
        .frame(height: 52)
        .quickLookPreview($previewURL)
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
        .accessibilityIdentifier("tool.attachments")
    }

    @ViewBuilder
    private func cell(index: Int, attachment: InlineImageAttachment) -> some View {
        let resolved = InlineImageAttachmentModel.state(
            for: attachment,
            transfer: transfer(for: attachment)
        )
        let state = failureOverride(attachment, state: resolved)
        if attachment.isImage {
            InlineImageAttachmentContent(
                state: state,
                attachment: attachment,
                frame: CGSize(width: 48, height: 48),
                cornerRadius: 10,
                onOpen: { openLightbox(at: index) },
                onCancel: { cancel(attachment) },
                onDownload: { ensure(attachment, manual: true) },
                onRetry: { ensure(attachment, manual: true) }
            )
            .matchedTransitionSource(id: index, in: zoomNamespace)
            .onAppear { ensure(attachment, manual: false) }
            .onDisappear { cancelAuto(attachment) }
        } else {
            fileChip(attachment: attachment, state: state)
        }
    }

    private func fileChip(
        attachment: InlineImageAttachment,
        state: InlineImageState
    ) -> some View {
        let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
        return Button {
            openFile(attachment, state: state)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: fileSymbol(for: attachment.mediaType))
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(.secondary)
                    .frame(width: 28, height: 28)
                    .background(
                        Color(.secondarySystemFill),
                        in: RoundedRectangle(cornerRadius: 7, style: .continuous)
                    )
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: displayName(attachment))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if let subtitle = fileSubtitle(attachment) {
                        Text(verbatim: subtitle)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                fileTrailingIndicator(state: state)
            }
            .padding(.horizontal, 8)
            .frame(height: 48)
            .frame(maxWidth: 190, alignment: .leading)
            .background(Color(.tertiarySystemFill), in: shape)
            .overlay { shape.strokeBorder(Color(.separator).opacity(0.35), lineWidth: 0.5) }
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("tool.attachment.\(attachment.reference)")
    }

    @ViewBuilder
    private func fileTrailingIndicator(state: InlineImageState) -> some View {
        switch state {
        case .downloading:
            ProgressView()
                .controlSize(.mini)
        case .loaded:
            EmptyView()
        case .needsManualDownload:
            Image(systemName: "arrow.down.circle")
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(.tertiary)
        case .failed:
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.system(size: 11))
                .foregroundStyle(.red)
        case .unavailable:
            EmptyView()
        }
    }

    private func fileSubtitle(_ attachment: InlineImageAttachment) -> String? {
        if attachment.size > 0 {
            return InlineImageAttachmentModel.byteCount(attachment.size)
        }
        let ext = URL(fileURLWithPath: attachment.name).pathExtension
        return ext.isEmpty ? nil : ext.uppercased()
    }

    private func transfer(for attachment: InlineImageAttachment) -> AttachmentTransfer? {
        guard let bridge, !hostId.isEmpty, !sessionId.isEmpty else { return nil }
        return bridge.attachmentTransfer(for: session, cacheKey: attachment.transferKey)
            ?? bridge.attachmentTransfer(for: session, ref: attachment.reference)
    }

    private func failureOverride(
        _ attachment: InlineImageAttachment,
        state: InlineImageState
    ) -> InlineImageState {
        guard failedKeys.contains(attachment.transferKey),
              transfer(for: attachment) == nil,
              attachment.available
        else { return state }
        return .failed
    }

    private func ensure(_ attachment: InlineImageAttachment, manual: Bool) {
        guard let bridge else { return }
        failedKeys.remove(attachment.transferKey)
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
                    failedKeys.insert(attachment.transferKey)
                }
            }
        }
    }

    private func cancelAuto(_ attachment: InlineImageAttachment) {
        guard let bridge else { return }
        bridge.cancelQueuedAutoAttachment(
            session: session,
            cacheKey: attachment.transferKey
        )
    }

    private func cancel(_ attachment: InlineImageAttachment) {
        guard let bridge else { return }
        bridge.dispatchIgnoringFailure(
            .cancelAttachment(session: session, attachmentRef: attachment.reference)
        )
    }

    private func openFile(_ attachment: InlineImageAttachment, state: InlineImageState) {
        if case .loaded(let url) = state {
            previewURL = url
        } else {
            ensure(attachment, manual: true)
        }
    }

    private func openLightbox(at cellIndex: Int) {
        var items: [ImageLightboxItem] = []
        var requestedIndex = 0
        for (index, attachment) in entries.enumerated() where attachment.isImage {
            guard case .loaded(let url) = InlineImageAttachmentModel.state(
                for: attachment,
                transfer: transfer(for: attachment)
            ) else { continue }
            if index == cellIndex {
                requestedIndex = items.count
            }
            items.append(ImageLightboxItem(
                url: url,
                name: attachment.name,
                byteSize: attachment.size,
                pixelWidth: attachment.width > 0 ? Int(attachment.width) : nil,
                pixelHeight: attachment.height > 0 ? Int(attachment.height) : nil,
                sourceIndex: index
            ))
        }
        guard !items.isEmpty else { return }
        activeSourceIndex = cellIndex
        presentation = ImageLightboxPresentation(items: items, index: requestedIndex)
    }

    private func displayName(_ attachment: InlineImageAttachment) -> String {
        attachment.name.isEmpty ? L10n.conversationAttachment.string : attachment.name
    }

    private func fileSymbol(for mediaType: String) -> String {
        if mediaType.contains("pdf") { return "doc.richtext" }
        if mediaType.hasPrefix("audio/") { return "waveform" }
        if mediaType.hasPrefix("video/") { return "play.rectangle" }
        return "doc"
    }
}
