// Quiet attachment card with a layered native preview.

import SwiftUI
import QuickLook
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit
#endif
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

    @State private var previewURL: URL?
    @State private var sheetURL: URL?
    @State private var showsTextSheet = false
    @State private var localError = false

    private var sessionRef: SessionRef { SessionRef(hostId: hostId, sessionId: sessionId) }
    private var transfer: AttachmentTransfer? {
        bridge?.attachmentTransfer(for: sessionRef, ref: attachmentRef)
    }
    private var isDownloading: Bool {
        transfer?.state == .queued || transfer?.state == .running
    }
    private var verifiedURL: URL? {
        guard let transfer, transfer.state == .completed, transfer.verified,
              let path = transfer.localPath, !path.isEmpty
        else { return nil }
        return URL(fileURLWithPath: path)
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
                    Text(verbatim: name.isEmpty ? L10n.conversationAttachment.string : name)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if size > 0 {
                        Text(verbatim: ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 6)
                trailing
            }
            .padding(10)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!available)
        .opacity(available ? 1 : 0.55)
        .quickLookPreview($previewURL)
        .sheet(isPresented: $showsTextSheet) {
            if let sheetURL {
                AttachmentPreviewSheet(
                    url: sheetURL,
                    name: name,
                    mediaType: mediaType,
                    isMarkdown: extensionName == "md" || extensionName == "markdown"
                )
                .privacyShieldFromEnvironment()
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("attachment.\(attachmentRef)")
    }

    @ViewBuilder
    private var leading: some View {
        if isImage, let verifiedURL, let image = UIImage(contentsOfFile: verifiedURL.path) {
            Image(uiImage: image)
                .resizable()
                .scaledToFill()
                .frame(width: 44, height: 44)
                .clipShape(RoundedRectangle(cornerRadius: 8))
                .accessibilityHidden(true)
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
        } else if verifiedURL != nil {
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
        if isDownloading {
            bridge?.dispatchIgnoringFailure(
                .cancelAttachment(session: sessionRef, attachmentRef: attachmentRef)
            )
            return
        }
        guard let url = verifiedURL else {
            Task { await download(overwrite: true) }
            return
        }
        if isText {
            sheetURL = url
            showsTextSheet = true
        } else {
            previewURL = url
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
            let slot = attachmentRef
                .unicodeScalars
                .map { CharacterSet.alphanumerics.contains($0) ? String($0) : "_" }
                .joined()
            let staging = base.appendingPathComponent(slot.isEmpty ? "item" : String(slot.prefix(64)), isDirectory: true)
            try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
            try await bridge.dispatch(.beginAttachmentDownload(
                session: SessionRef(hostId: hostId, sessionId: sessionId),
                attachmentRef: attachmentRef,
                destination: staging.path,
                // The card shows the Source display name, which is a filename
                // suggestion rather than an explicit local name. Core rejects
                // path separators in explicit names and sanitizes the Source
                // suggestion to its last component when no explicit name is
                // supplied.
                fileName: nil,
                overwrite: overwrite,
                mediaType: mediaType,
                name: name
            ))
            bridge.refresh(.attachments)
        } catch {
            localError = true
        }
    }
}

struct AttachmentPreviewSheet: View {
    @Environment(\.dismiss) private var dismiss
    let url: URL
    let name: String
    let mediaType: String
    let isMarkdown: Bool

    @State private var copied = false

    private var text: String {
        (try? String(contentsOf: url, encoding: .utf8)) ?? ""
    }

    var body: some View {
        NavigationStack {
            Group {
                if isMarkdown {
                    ScrollView {
                        MarkdownView(text: text, messageId: url.lastPathComponent)
                            .padding()
                    }
                } else {
                    ScrollView([.vertical, .horizontal]) {
                        Text(CodeHighlighter.highlight(text, language: language))
                            .font(.system(.callout, design: .monospaced))
                            .textSelection(.enabled)
                            .padding()
                    }
                }
            }
            .navigationTitle(name)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItemGroup(placement: .topBarTrailing) {
                    ShareLink(item: url) {
                        Image(systemName: "square.and.arrow.up")
                    }
                    Button {
                        PlatformPasteboard.setString(text)
                        copied = true
                    } label: {
                        Image(systemName: copied ? "checkmark" : "doc.on.doc")
                    }
                    Button(L10n.commonDone.key) { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private var language: String? {
        let ext = url.pathExtension
        return ext.isEmpty ? mediaType : ext
    }
}
