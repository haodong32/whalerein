// Attachment text/markdown preview sheet and its text loader, split out of
// `AttachmentBlockView.swift` to stay inside the view-size budget.

import Observation
import SwiftUI
import WhaleReinMobile

enum AttachmentPreviewText: Equatable, Sendable {
    case text(String)
    case unavailable
    case tooLarge
}

enum AttachmentPreviewTextLoader {
    /// Previewing is a convenience, not a bulk reader. Files above this bound
    /// keep the unavailable state instead of blocking the UI.
    static let maxBytes = 4 * 1024 * 1024

    static func load(from url: URL, maxBytes: Int = maxBytes) -> AttachmentPreviewText {
        guard let values = try? url.resourceValues(forKeys: [.fileSizeKey]),
              let fileSize = values.fileSize
        else { return .unavailable }
        if fileSize > maxBytes { return .tooLarge }
        guard FileManager.default.fileExists(atPath: url.path),
              let text = try? String(contentsOf: url, encoding: .utf8)
        else { return .unavailable }
        return .text(text)
    }

    /// Perform the filesystem read away from the main actor.
    static func loadOffMain(
        from url: URL,
        maxBytes: Int = maxBytes
    ) async -> AttachmentPreviewText {
        await Task.detached(priority: .userInitiated) {
            AttachmentPreviewTextLoader.load(from: url, maxBytes: maxBytes)
        }.value
    }

    /// Whether the previewed file still exists. The sheet's Share control asks
    /// the model, never the view, and the check runs off the main actor.
    static func existsOffMain(at url: URL) async -> Bool {
        await Task.detached(priority: .utility) {
            FileManager.default.fileExists(atPath: url.path)
        }.value
    }
}

/// Owns the one-shot off-main preview load. The view observes this model from
/// `@State` and reads the file once per URL in `.task(id: url)`. It also owns
/// whether the local copy still exists, so no view body performs file I/O.
@MainActor
@Observable
final class AttachmentPreviewModel {
    private(set) var content: AttachmentPreviewText?
    private(set) var fileExists = false
    private var loadedURL: URL?
    private let existence: @Sendable (URL) async -> Bool
    private let loader: @Sendable (URL) async -> AttachmentPreviewText

    init(
        existence: @escaping @Sendable (URL) async -> Bool = {
            await AttachmentPreviewTextLoader.existsOffMain(at: $0)
        },
        loader: @escaping @Sendable (URL) async -> AttachmentPreviewText = {
            await AttachmentPreviewTextLoader.loadOffMain(from: $0)
        }
    ) {
        self.existence = existence
        self.loader = loader
    }

    func load(url: URL) async {
        guard loadedURL != url else { return }
        loadedURL = url
        content = nil
        fileExists = false
        let exists = await existence(url)
        guard loadedURL == url else { return }
        fileExists = exists
        let loaded = await loader(url)
        guard loadedURL == url else { return }
        content = loaded
    }
}

struct AttachmentPreviewSheet: View {
    @Environment(\.dismiss) private var dismiss
    let url: URL
    let name: String
    let mediaType: String
    let isMarkdown: Bool

    @State private var model: AttachmentPreviewModel
    @State private var copyFeedback = CopyFeedback()

    init(
        url: URL,
        name: String,
        mediaType: String,
        isMarkdown: Bool,
        loader: @escaping @Sendable (URL) async -> AttachmentPreviewText = {
            await AttachmentPreviewTextLoader.loadOffMain(from: $0)
        }
    ) {
        self.url = url
        self.name = name
        self.mediaType = mediaType
        self.isMarkdown = isMarkdown
        _model = State(initialValue: AttachmentPreviewModel(loader: loader))
    }

    private var displayTitle: String {
        name.isEmpty ? L10n.conversationAttachment.string : name
    }

    var body: some View {
        NavigationStack {
            Group {
                if case .text(let text)? = model.content, isMarkdown {
                    ScrollView {
                        MarkdownView(text: text, messageId: url.lastPathComponent)
                            .padding()
                    }
                } else if case .text(let text)? = model.content {
                    ScrollView([.vertical, .horizontal]) {
                        Text(CodeHighlighter.highlight(text, language: language))
                            .font(.system(.callout, design: .monospaced))
                            .textSelection(.enabled)
                            .padding()
                    }
                } else if case .tooLarge? = model.content {
                    tooLargePreview
                        .accessibilityIdentifier("attachment.preview.tooLarge")
                } else if case .unavailable? = model.content {
                    unavailablePreview
                        .accessibilityIdentifier("attachment.preview.unavailable")
                } else {
                    ProgressView()
                        .accessibilityIdentifier("attachment.preview.loading")
                }
            }
            .navigationTitle(displayTitle)
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItemGroup(placement: .topBarTrailing) {
                    if model.fileExists {
                        ShareLink(item: url) {
                            Image(systemName: "square.and.arrow.up")
                        }
                        .accessibilityLabel(Text(L10nKey.conversationAttachmentShare.key))
                        .accessibilityIdentifier("attachment.preview.share")
                    }
                    if case .text(let text)? = model.content {
                        Button {
                            PlatformPasteboard.setString(text)
                            copyFeedback.markCopied()
                        } label: {
                            Image(systemName: copyFeedback.isCopied ? "checkmark" : "doc.on.doc")
                        }
                        .accessibilityLabel(Text(L10nKey.conversationAttachmentCopy.key))
                        .accessibilityValue(Text(copyFeedback.isCopied ? L10nKey.commonCopied.key : ""))
                        .accessibilityIdentifier("attachment.preview.copy")
                    }
                    Button(L10n.commonDone.key) { dismiss() }
                }
            }
        }
        .task(id: url) {
            await model.load(url: url)
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private var tooLargePreview: some View {
        VStack(spacing: 8) {
            Image(systemName: "doc.text.magnifyingglass")
                .foregroundStyle(.secondary)
            Text(L10n.conversationAttachmentTooLarge.string)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding()
    }

    private var unavailablePreview: some View {
        VStack(spacing: 8) {
            Image(systemName: "exclamationmark.triangle")
                .foregroundStyle(.secondary)
            Text(L10n.conversationAttachmentUnavailable.string)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding()
    }

    /// Resolves the syntax-highlighting language hint from the logical filename
    /// first (since local cached copies often use extensionless content-addressed
    /// keys), then the file URL's extension, and finally the MIME media type.
    static func resolvedLanguage(name: String, url: URL, mediaType: String) -> String? {
        let nameExt = URL(fileURLWithPath: name).pathExtension
        if !nameExt.isEmpty { return nameExt }
        let urlExt = url.pathExtension
        if !urlExt.isEmpty { return urlExt }
        return mediaType.isEmpty ? nil : mediaType
    }

    private var language: String? {
        Self.resolvedLanguage(name: name, url: url, mediaType: mediaType)
    }
}
