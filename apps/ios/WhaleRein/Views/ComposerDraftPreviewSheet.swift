// Pre-send preview for one composer draft attachment.
//
// A local phone upload shows its staged bytes (inline image or the native
// QuickLook viewer) plus name and size. A remote reference is a Host path with
// no local bytes, so it shows path metadata only.

import SwiftUI

struct ComposerDraftPreviewSheet: View {
    let item: ComposerDraftItem

    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            content
                .navigationTitle(L10nKey.composerPreviewTitle.key)
                .inlineNavigationTitle()
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10n.commonDone.key) { dismiss() }
                    }
                }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .accessibilityIdentifier("composer.preview.sheet")
    }

    @ViewBuilder
    private var content: some View {
        switch item {
        case let .localUpload(_, name, sizeText, kind, thumbnailPath, stagingPath):
            localUpload(
                name: name,
                sizeText: sizeText,
                kind: kind,
                thumbnailPath: thumbnailPath,
                stagingPath: stagingPath
            )
        case let .remoteRef(_, hostName, displayPath, fullPath, kind):
            remoteReference(
                hostName: hostName,
                displayPath: displayPath,
                fullPath: fullPath,
                kind: kind
            )
        }
    }

    private func localUpload(
        name: String,
        sizeText: String,
        kind: ComposerLocalUploadKind,
        thumbnailPath: String?,
        stagingPath: String?
    ) -> some View {
        let fileURL = [stagingPath, thumbnailPath]
            .compactMap { $0 }
            .map { URL(fileURLWithPath: $0) }
            .first { FileManager.default.fileExists(atPath: $0.path) }

        return Form {
            if let fileURL, kind != .file {
                Section {
                    LocalUploadPreviewImage(url: fileURL)
                        .listRowInsets(EdgeInsets())
                }
            }
            Section {
                LabeledContent(L10nKey.composerPreviewFile.key) {
                    Text(verbatim: name)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                LabeledContent(L10nKey.composerPreviewSize.key) {
                    Text(verbatim: sizeText)
                }
            } header: {
                Text(L10nKey.composerPreviewLocalTitle.key)
            }
            if let fileURL, kind == .file {
                Section {
                    QuickLookSection(url: fileURL)
                }
            }
        }
    }

    private func remoteReference(
        hostName: String,
        displayPath: String,
        fullPath: String,
        kind: RemoteEntryKind
    ) -> some View {
        Form {
            Section {
                LabeledContent(L10nKey.composerPreviewHost.key) {
                    Text(verbatim: hostName)
                }
                LabeledContent(L10nKey.composerPreviewPath.key) {
                    Text(verbatim: displayPath)
                        .lineLimit(2)
                        .truncationMode(.middle)
                }
                LabeledContent(L10nKey.composerPreviewKind.key) {
                    Text(verbatim: kind == .directory
                        ? L10nKey.composerCompletionSectionFolder.string
                        : L10nKey.composerCompletionSectionFile.string)
                }
            } header: {
                Text(L10nKey.composerPreviewRemoteTitle.key)
            }
            Section {
                Text(verbatim: fullPath)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
            }
        }
    }
}

/// Inline QuickLook viewer for a local staged document.
private struct QuickLookSection: View {
    let url: URL

    var body: some View {
        #if canImport(QuickLook)
        QuickLookPreview(urls: [url])
            .frame(minHeight: 360)
            .accessibilityIdentifier("composer.preview.quickLook")
        #else
        Text(verbatim: url.lastPathComponent)
            .font(.footnote)
        #endif
    }
}
