// Quiet attachment card with a layered native preview.

import SwiftUI
import QuickLook
import UniformTypeIdentifiers
import WhaleReinMobile

struct AttachmentBlockView: View {
    let embeddedInBubble: Bool
    @State private var model: AttachmentThumbnailModel
    @State private var previewURL: URL?
    @State private var sheetURL: URL?
    @State private var showsTextSheet = false

    init(
        bridge: AppStateBridge?,
        mediaType: String,
        name: String,
        size: UInt64,
        available: Bool,
        attachmentRef: String,
        hostId: String,
        sessionId: String,
        embeddedInBubble: Bool = false
    ) {
        self.embeddedInBubble = embeddedInBubble
        _model = State(initialValue: AttachmentThumbnailModel(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            mediaType: mediaType,
            name: name,
            size: size,
            available: available,
            attachmentRef: attachmentRef
        ))
    }

    var body: some View {
        Button(action: activate) {
            HStack(spacing: 10) {
                leading
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: model.displayName)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if model.size > 0 {
                        Text(verbatim: ByteCountFormatter.string(fromByteCount: Int64(model.size), countStyle: .file))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    if let failureMessage = model.failureMessage {
                        Text(failureMessage)
                            .font(.caption2)
                            .foregroundStyle(.red)
                            .lineLimit(2)
                            .accessibilityIdentifier("attachment.error.\(model.attachmentRef)")
                    }
                    if let unavailableMessage = model.unavailableMessage {
                        Text(unavailableMessage)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                            .accessibilityIdentifier("attachment.unavailable.\(model.attachmentRef)")
                    }
                }
                Spacer(minLength: 6)
                trailing
            }
            .padding(10)
            .background(embeddedInBubble ? Color(.systemBackground) : Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .overlay { if embeddedInBubble { RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(Color(.separator).opacity(0.25), lineWidth: 0.5) } }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(model.isUnavailable)
        .opacity(model.isUnavailable ? 0.55 : 1)
        .accessibilityLabel(Text(model.accessibilityLabelText))
        .accessibilityValue(Text(model.progressValue))
        .accessibilityHint(Text(model.accessibilityHintText))
        .quickLookPreview($previewURL)
        .sheet(isPresented: $showsTextSheet) {
            if let sheetURL {
                AttachmentPreviewSheet(
                    url: sheetURL,
                    name: model.displayName,
                    mediaType: model.mediaType,
                    isMarkdown: AttachmentCardPresentation.isMarkdown(
                        name: model.name,
                        mediaType: model.mediaType
                    )
                )
            }
        }
        .task(id: model.verifiedPath) {
            await model.refreshLocalFileExistence()
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("attachment.\(model.attachmentRef)")
    }

    @ViewBuilder
    private var leading: some View {
        if model.isImage, let openableURL = model.openableURL {
            AttachmentThumbnail(url: openableURL)
        } else {
            Image(systemName: symbol)
                .font(.title3)
                .foregroundStyle(.secondary)
                .frame(width: 36, height: 36)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                .accessibilityHidden(true)
        }
    }

    @ViewBuilder
    private var trailing: some View {
        if model.isDownloading {
            ZStack {
                Circle()
                    .stroke(Color.secondary.opacity(0.2), lineWidth: 2.5)
                if let transfer = model.transfer, transfer.total > 0 {
                    Circle()
                        .trim(from: 0, to: model.progressFraction)
                        .stroke(Color.accentColor, style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
                        .rotationEffect(.degrees(-90))
                } else {
                    ProgressView().controlSize(.mini)
                }
                Image(systemName: "xmark")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            }
            .frame(width: 26, height: 26)
            .accessibilityLabel(Text(L10n.conversationAttachmentCancel.key))
        } else if model.localError || model.transfer?.state == .failed {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.red)
        } else if model.openableURL != nil {
            Image(systemName: model.isImage ? "photo" : model.isText ? "doc.text" : "arrow.up.forward.app")
                .foregroundStyle(.secondary)
        } else {
            Image(systemName: "arrow.down.circle")
                .foregroundStyle(.secondary)
        }
    }

    private var symbol: String {
        if model.isImage { return "photo" }
        if model.isText { return extensionName == "md" ? "text.document" : "chevron.left.forwardslash.chevron.right" }
        if model.mediaType.contains("pdf") { return "doc.richtext" }
        if model.mediaType.hasPrefix("audio/") { return "waveform" }
        if model.mediaType.hasPrefix("video/") { return "play.rectangle" }
        return "doc"
    }

    private var extensionName: String {
        URL(fileURLWithPath: model.name).pathExtension.lowercased()
    }

    private func activate() {
        guard let request = model.activate() else { return }
        switch request {
        case .quickLook(let url):
            previewURL = url
        case .textSheet(let url):
            sheetURL = url
            showsTextSheet = true
        }
    }
}
