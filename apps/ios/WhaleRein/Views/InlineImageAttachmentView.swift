// Single inline image attachment inside a message row.
//
// The bridge-aware view resolves the live transfer from Core on every render
// (nothing attachment-specific is stored in @State), schedules the automatic
// prefetch on appear, cancels it on disappear and presents the lightbox for a
// verified local copy. `InlineImageAttachmentContent` is the pure renderer the
// snapshot suite drives with explicit states.

import SwiftUI
import UIKit
import WhaleReinMobile

struct InlineImageAttachmentView: View {
    let bridge: AppStateBridge
    let attachment: InlineImageAttachment
    let hostId: String
    let sessionId: String
    var cornerRadius: CGFloat = InlineImageAttachmentModel.cornerRadius

    @Namespace private var zoomNamespace
    @State private var presentation: ImageLightboxPresentation?
    /// Set when Core rejects the ensure before any transfer exists, so the frame
    /// shows a retry capsule instead of a permanent loading ring.
    @State private var ensureFailed = false

    private var session: SessionRef {
        SessionRef(hostId: hostId, sessionId: sessionId)
    }

    private var transfer: AttachmentTransfer? {
        bridge.attachmentTransfer(for: session, cacheKey: attachment.transferKey)
            ?? bridge.attachmentTransfer(for: session, ref: attachment.reference)
    }

    private var state: InlineImageState {
        let resolved = InlineImageAttachmentModel.state(for: attachment, transfer: transfer)
        if ensureFailed, transfer == nil, attachment.available {
            return .failed
        }
        return resolved
    }

    private var frame: CGSize {
        InlineImageAttachmentModel.frame(for: attachment)
    }

    var body: some View {
        InlineImageAttachmentContent(
            state: state,
            attachment: attachment,
            frame: frame,
            cornerRadius: cornerRadius,
            onOpen: openLightbox,
            onCancel: cancelActiveDownload,
            onDownload: { retry(manual: true) },
            onRetry: { retry(manual: true) }
        )
        .matchedTransitionSource(id: "inline-image", in: zoomNamespace)
        .onAppear { ensure(manual: false) }
        .onChange(of: transfer?.state) { _, _ in
            if transfer != nil { ensureFailed = false }
        }
        .onDisappear { cancelQueuedAutoPrefetch() }
        .fullScreenCover(item: $presentation) { presentation in
            ImageLightboxView(
                items: presentation.items,
                initialIndex: presentation.index,
                usesZoomTransition: true
            )
            .navigationTransition(.zoom(sourceID: "inline-image", in: zoomNamespace))
        }
    }

    private func retry(manual: Bool) {
        ensureFailed = false
        ensure(manual: manual)
    }

    private func ensure(manual: Bool) {
        let session = session
        let attachment = attachment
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
                ensureFailed = false
            } catch {
                // Core refused before creating a transfer (host removed or a
                // memory-only client). Surface retry instead of spinning.
                if transfer == nil, attachment.available {
                    ensureFailed = true
                }
            }
        }
    }

    private func cancelQueuedAutoPrefetch() {
        bridge.cancelQueuedAutoAttachment(
            session: session,
            cacheKey: attachment.transferKey
        )
    }

    private func cancelActiveDownload() {
        bridge.dispatchIgnoringFailure(
            .cancelAttachment(session: session, attachmentRef: attachment.reference)
        )
    }

    private func openLightbox() {
        guard case .loaded(let url) = state else { return }
        let item = ImageLightboxItem(
            url: url,
            name: attachment.name,
            byteSize: attachment.size,
            pixelWidth: attachment.width > 0 ? Int(attachment.width) : nil,
            pixelHeight: attachment.height > 0 ? Int(attachment.height) : nil
        )
        presentation = ImageLightboxPresentation(items: [item], index: 0)
    }
}
