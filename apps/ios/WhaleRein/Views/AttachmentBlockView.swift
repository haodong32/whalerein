// Quiet attachment card with a layered native preview.

import SwiftUI
import QuickLook
import UniformTypeIdentifiers
import WhaleReinMobile

struct AttachmentBlockView: View {
    let bridge: AppStateBridge?
    let mediaType: String
    let name: String
    let size: UInt64
    let available: Bool
    let attachmentRef: String
    let hostId: String
    let sessionId: String
    var embeddedInBubble: Bool = false

    @State private var previewURL: URL?
    @State private var sheetURL: URL?
    @State private var showsTextSheet = false
    @State private var localError = false
    #if DEBUG
    var beginDownloadOverride: (() async throws -> Void)?
    #endif

    private var sessionRef: SessionRef { SessionRef(hostId: hostId, sessionId: sessionId) }
    private var transfer: AttachmentTransfer? {
        bridge?.attachmentTransfer(for: sessionRef, ref: attachmentRef)
    }
    private var isDownloading: Bool {
        transfer?.state == .queued || transfer?.state == .running
    }
    private var displayName: String {
        AttachmentCardPresentation.displayName(name)
    }
    /// The verified local path reported by Core, whether or not the file still
    /// exists on disk.
    private var verifiedURL: URL? {
        guard let transfer, transfer.state == .completed, transfer.verified,
              let path = transfer.localPath, !path.isEmpty
        else { return nil }
        return URL(fileURLWithPath: path)
    }
    private var failureMessage: String? {
        AttachmentCardPresentation.failureMessage(
            state: transfer?.state,
            error: transfer?.error,
            localError: localError
        )
    }
    private var localFileExists: Bool {
        guard let url = verifiedURL else { return false }
        return FileManager.default.fileExists(atPath: url.path)
    }
    private var openableLocalURL: URL? {
        guard let url = verifiedURL, localFileExists else { return nil }
        return url
    }
    private var unavailableMessage: String? {
        AttachmentCardPresentation.unavailableMessage(
            available: available,
            localVerified: verifiedURL != nil,
            localFileExists: localFileExists
        )
    }
    private var isUnavailable: Bool {
        unavailableMessage != nil
    }
    private var accessibilityLabelText: String {
        AttachmentCardPresentation.accessibilityLabel(
            name: name,
            failure: failureMessage,
            unavailable: unavailableMessage,
            isDownloading: isDownloading
        )
    }
    private var accessibilityHintText: String {
        AttachmentCardPresentation.accessibilityHint(
            isDownloading: isDownloading,
            unavailable: unavailableMessage
        )
    }
    private var progressValueText: String {
        guard isDownloading, let transfer else { return "" }
        return AttachmentCardPresentation.progressValue(
            received: transfer.received,
            total: transfer.total
        )
    }
    private var isImage: Bool { mediaType.hasPrefix("image/") || mediaType == "image" }
    private var isText: Bool {
        mediaType.hasPrefix("text/")
            || mediaType.contains("json")
            || mediaType.contains("xml")
            || ["md", "markdown", "rs", "swift", "ts", "tsx", "js", "py", "go", "json", "toml", "yaml", "yml", "log", "txt", "sh", "sql", "diff"]
                .contains(extensionName)
    }
    private var extensionName: String {
        URL(fileURLWithPath: name).pathExtension.lowercased()
    }

    var body: some View {
        Button(action: activate) {
            HStack(spacing: 10) {
                leading
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: displayName)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if size > 0 {
                        Text(verbatim: ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    if let failureMessage {
                        Text(failureMessage)
                            .font(.caption2)
                            .foregroundStyle(.red)
                            .lineLimit(2)
                            .accessibilityIdentifier("attachment.error.\(attachmentRef)")
                    }
                    if let unavailableMessage {
                        Text(unavailableMessage)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                            .accessibilityIdentifier("attachment.unavailable.\(attachmentRef)")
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
        .disabled(isUnavailable)
        .opacity(isUnavailable ? 0.55 : 1)
        .accessibilityLabel(Text(accessibilityLabelText))
        .accessibilityValue(Text(progressValueText))
        .accessibilityHint(Text(accessibilityHintText))
        .quickLookPreview($previewURL)
        .sheet(isPresented: $showsTextSheet) {
            if let sheetURL {
                AttachmentPreviewSheet(
                    url: sheetURL,
                    name: displayName,
                    mediaType: mediaType,
                    isMarkdown: AttachmentCardPresentation.isMarkdown(
                        name: name,
                        mediaType: mediaType
                    )
                )
                .privacyShieldFromEnvironment()
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("attachment.\(attachmentRef)")
    }

    @ViewBuilder
    private var leading: some View {
        if isImage, let openableLocalURL {
            AttachmentThumbnail(url: openableLocalURL)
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
        if isDownloading {
            ZStack {
                Circle()
                    .stroke(Color.secondary.opacity(0.2), lineWidth: 2.5)
                if let transfer, transfer.total > 0 {
                    Circle()
                        .trim(from: 0, to: progressFraction(transfer))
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
        } else if localError || transfer?.state == .failed {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.red)
        } else if openableLocalURL != nil {
            Image(systemName: isImage ? "photo" : isText ? "doc.text" : "arrow.up.forward.app")
                .foregroundStyle(.secondary)
        } else {
            Image(systemName: "arrow.down.circle")
                .foregroundStyle(.secondary)
        }
    }

    private var symbol: String {
        if isImage { return "photo" }
        if isText { return extensionName == "md" ? "text.document" : "chevron.left.forwardslash.chevron.right" }
        if mediaType.contains("pdf") { return "doc.richtext" }
        if mediaType.hasPrefix("audio/") { return "waveform" }
        if mediaType.hasPrefix("video/") { return "play.rectangle" }
        return "doc"
    }

    private func progressFraction(_ transfer: AttachmentTransfer) -> Double {
        guard transfer.total > 0 else { return 0 }
        return min(max(Double(transfer.received) / Double(transfer.total), 0), 1)
    }

    private func activate() {
        let action = AttachmentCardPresentation.action(
            isDownloading: isDownloading,
            localVerified: verifiedURL != nil,
            localFileExists: localFileExists,
            sourceAvailable: available
        )
        switch action {
        case .cancelDownload:
            bridge?.dispatchIgnoringFailure(
                .cancelAttachment(session: sessionRef, attachmentRef: attachmentRef)
            )
        case .openLocalCopy:
            guard let url = openableLocalURL else { return }
            if isText {
                sheetURL = url
                showsTextSheet = true
            } else {
                previewURL = url
            }
        case .download, .redownloadMissingLocalCopy:
            Task { await download(overwrite: true) }
        case nil:
            break
        }
    }

    func download(overwrite: Bool) async {
        guard let bridge else { return }
        localError = false
        do {
            let base = try AppStorageLocations.attachmentStagingDirectory(
                in: bridge.dataDirectory,
                hostId: hostId,
                sessionId: sessionId
            )
            let staging = base.appendingPathComponent(
                AppStorageLocations.attachmentSlot(for: attachmentRef),
                isDirectory: true
            )
            try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
            #if DEBUG
            if let beginDownloadOverride {
                try await beginDownloadOverride()
            } else {
                try await bridge.dispatch(.beginAttachmentDownload(
                    session: SessionRef(hostId: hostId, sessionId: sessionId),
                    attachmentRef: attachmentRef,
                    destination: staging.path,
                    fileName: nil,
                    overwrite: overwrite,
                    mediaType: mediaType,
                    name: name
                ))
            }
            #else
            try await bridge.dispatch(.beginAttachmentDownload(
                session: SessionRef(hostId: hostId, sessionId: sessionId),
                attachmentRef: attachmentRef,
                destination: staging.path,
                fileName: nil,
                overwrite: overwrite,
                mediaType: mediaType,
                name: name
            ))
            #endif
            bridge.refresh(.attachments)
        } catch {
            localError = true
        }
    }
}
