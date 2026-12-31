// Pre-send preview for one composer draft attachment.
//
// A local phone upload shows its staged bytes (inline image or native
// QuickLook viewer) plus name and size. A remote reference is a Host path with
// no local bytes, so it shows path metadata only.

import QuickLook
import SwiftUI
import UniformTypeIdentifiers

struct ComposerDraftPreviewSheet: View {
    let item: ComposerDraftItem

    @Environment(\.dismiss) private var dismiss
    @State private var resolvedLocalURL: URL?
    @State private var quickLookURL: URL?

    var body: some View {
        NavigationStack {
            content
                .scrollContentBackground(.hidden)
                .background(Color(.systemGroupedBackground))
                .navigationTitle(L10nKey.composerPreviewTitle.key)
                .inlineNavigationTitle()
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10n.commonDone.key) { dismiss() }
                    }
                }
        }
        .quickLookPreview($quickLookURL)
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .presentationBackground(Color(.systemGroupedBackground))
        .accessibilityIdentifier("composer.preview.sheet")
        .task(id: item.id) {
            resolvedLocalURL = await resolveLocalFileURL(for: item)
        }
    }

    @ViewBuilder
    private var content: some View {
        switch item {
        case let .localUpload(_, name, sizeText, kind, _, _):
            localUpload(name: name, sizeText: sizeText, kind: kind)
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
        kind: ComposerLocalUploadKind
    ) -> some View {
        let isImage = kind != .file || isImageFileName(name)
        return List {
            if let fileURL = resolvedLocalURL, isImage {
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
            if let fileURL = resolvedLocalURL, !isImage {
                Section {
                    Button {
                        quickLookURL = fileURL
                    } label: {
                        Label(
                            L10nKey.composerPreviewOpenQuickLook.string,
                            systemImage: "doc.text.magnifyingglass"
                        )
                    }
                    .accessibilityIdentifier("composer.preview.quickLook")
                }
            }
        }
        .listStyle(.insetGrouped)
    }

    private func remoteReference(
        hostName: String,
        displayPath: String,
        fullPath: String,
        kind: RemoteEntryKind
    ) -> some View {
        List {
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
        .listStyle(.insetGrouped)
    }

    private func isImageFileName(_ name: String) -> Bool {
        let ext = (name as NSString).pathExtension
        guard !ext.isEmpty, let type = UTType(filenameExtension: ext) else { return false }
        return type.conforms(to: .image) && !type.conforms(to: .svg)
    }

    private func resolveLocalFileURL(for item: ComposerDraftItem) async -> URL? {
        guard case let .localUpload(_, _, _, _, thumbnailPath, stagingPath) = item else {
            return nil
        }
        let candidates = [stagingPath, thumbnailPath].compactMap { $0 }
        guard !candidates.isEmpty else { return nil }
        return await Task.detached(priority: .userInitiated) {
            candidates
                .map { URL(fileURLWithPath: $0) }
                .first { FileManager.default.fileExists(atPath: $0.path) }
        }.value
    }
}
